#![cfg(windows)]
#![forbid(unsafe_code)]

use anyhow::{Context, Result, bail, ensure};
use meditor_core::{
    export::ffmpeg_on_path,
    project::{Caption, Project, Track},
};
use meditord::rpc::{RpcStream, call_rpc};
use serde_json::{Value, json};
use std::{
    env,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::Mutex,
    thread,
    time::{Duration, Instant},
};

static MEDITORD_BIN_LOCK: Mutex<Option<PathBuf>> = Mutex::new(None);

fn ensure_meditord_bin() -> Result<PathBuf> {
    let mut cache = MEDITORD_BIN_LOCK
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(path) = cache.as_ref()
        && path.is_file()
    {
        return Ok(path.clone());
    }

    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .context("crates dir")?
        .parent()
        .context("rust workspace dir")?
        .join("Cargo.toml");
    let cargo = env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
    let mut cmd = Command::new(cargo);
    cmd.args([
        "build",
        "--locked",
        "--manifest-path",
        manifest.to_str().context("manifest utf-8")?,
        "-p",
        "meditord",
        "--bin",
        "meditord",
        "--message-format=json-render-diagnostics",
    ]);
    if !cfg!(debug_assertions) {
        cmd.arg("--release");
    }

    let output = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .output()
        .context("failed to build meditord")?;
    ensure!(
        output.status.success(),
        "cargo build -p meditord failed ({})",
        output.status
    );

    let stdout = String::from_utf8(output.stdout).context("cargo json utf-8")?;
    let bin_path = stdout
        .lines()
        .filter_map(|line| serde_json::from_str::<Value>(line).ok())
        .filter(|msg| {
            msg["reason"] == "compiler-artifact"
                && msg["target"]["name"] == "meditord"
                && msg["target"]["kind"]
                    .as_array()
                    .is_some_and(|kinds| kinds.iter().any(|kind| kind == "bin"))
        })
        .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
        .next_back()
        .context("cargo did not report meditord executable")?;
    ensure!(
        bin_path.is_file(),
        "meditord binary missing at {}",
        bin_path.display()
    );
    *cache = Some(bin_path.clone());
    Ok(bin_path)
}

fn create_minimal_fixture(dir: &Path) -> Result<PathBuf> {
    let video_path = dir.join("sample.mp4");
    let status = Command::new(ffmpeg_on_path()?)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=2:size=320x180:rate=30",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&video_path)
        .stdin(Stdio::null())
        .status()?;
    ensure!(
        status.success(),
        "ffmpeg failed to synthesize fixture video"
    );

    let wav_path = dir.join("voice.wav");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&wav_path, spec)?;
    for frame in 0..(2 * 48_000) {
        let t = frame as f64 / 48_000.0;
        let sample = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 12_000.0).round() as i16;
        writer.write_sample(sample)?;
        writer.write_sample(sample)?;
    }
    writer.finalize()?;

    let mut project = Project::new(
        video_path,
        vec![Track {
            path: wav_path,
            name: "voice".into(),
            offset_us: 0,
            gain: 1.0,
        }],
    )?;
    project.captions.push(Caption {
        id: "sub_01".into(),
        start_us: 200_000,
        end_us: 1_500_000,
        speaker: "話者A".into(),
        text: "Windows Named Pipe E2E テスト".into(),
    });
    let project_path = dir.join("win_pipe_fixture.json");
    project.save(&project_path)?;
    Ok(project_path)
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn as_mut(&mut self) -> &mut Child {
        self.0.as_mut().expect("child already taken")
    }

    fn wait_exit(&mut self) -> Result<std::process::ExitStatus> {
        let mut child = self.0.take().expect("child already taken");
        Ok(child.wait()?)
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct McpProcessClient {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl McpProcessClient {
    fn spawn(socket_path: &Path, project_path: &Path, meditord_bin: &Path) -> Result<Self> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_meditor-mcp"))
            .arg("--socket")
            .arg(socket_path)
            .arg("--project")
            .arg(project_path)
            .arg("--meditord")
            .arg(meditord_bin)
            .arg("--shutdown-daemon-on-exit")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .context("failed to spawn meditor-mcp")?;
        let stdin = child.stdin.take().context("stdin missing")?;
        let stdout = BufReader::new(child.stdout.take().context("stdout missing")?);
        Ok(Self {
            child: Some(child),
            stdin: Some(stdin),
            stdout,
            next_id: 1,
        })
    }

    fn send_notification(&mut self, method: &str, params: Value) -> Result<()> {
        let msg = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        });
        let mut encoded = serde_json::to_string(&msg)?;
        encoded.push('\n');
        let stdin = self.stdin.as_mut().context("stdin closed")?;
        stdin.write_all(encoded.as_bytes())?;
        stdin.flush()?;
        Ok(())
    }

    fn request(&mut self, method: &str, params: Value) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let mut encoded = serde_json::to_string(&msg)?;
        encoded.push('\n');
        let stdin = self.stdin.as_mut().context("stdin closed")?;
        stdin.write_all(encoded.as_bytes())?;
        stdin.flush()?;

        let mut line = String::new();
        let bytes = self.stdout.read_line(&mut line)?;
        ensure!(
            bytes > 0,
            "meditor-mcp closed stdout before responding to {method}"
        );
        let resp: Value = serde_json::from_str(&line)
            .with_context(|| format!("invalid JSON-RPC line from meditor-mcp: {line}"))?;
        ensure!(
            resp["id"] == id,
            "JSON-RPC id mismatch: expected {id}, got {}",
            resp["id"]
        );
        Ok(resp)
    }

    fn close(mut self) -> Result<()> {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let status = child.wait()?;
            ensure!(status.success(), "meditor-mcp exited with {status}");
        }
        Ok(())
    }
}

impl Drop for McpProcessClient {
    fn drop(&mut self) {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn windows_named_pipe_direct_daemon_ping_and_persistent_stream() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project_path = create_minimal_fixture(dir.path())?;
    let socket_path = dir.path().join("direct_ping.sock");
    let meditord_bin = ensure_meditord_bin()?;

    let child = Command::new(&meditord_bin)
        .arg("--socket")
        .arg(&socket_path)
        .arg("--project")
        .arg(&project_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .context("failed to spawn meditord subprocess")?;
    let daemon_pid = child.id();
    let mut daemon = ChildGuard::new(child);

    let deadline = Instant::now() + Duration::from_secs(10);
    let ping = loop {
        match call_rpc(&socket_path, "daemon.ping", json!({})) {
            Ok(resp) => break resp,
            Err(err) => {
                if let Some(status) = daemon.as_mut().try_wait()? {
                    let mut stderr = String::new();
                    if let Some(mut err_pipe) = daemon.as_mut().stderr.take() {
                        let _ = err_pipe.read_to_string(&mut stderr);
                    }
                    bail!("meditord exited early ({status}): {stderr}");
                }
                if Instant::now() >= deadline {
                    bail!("timed out waiting for meditord Named Pipe: {err:#}");
                }
                thread::sleep(Duration::from_millis(50));
            }
        }
    };

    assert!(ping.error.is_none(), "daemon.ping error: {:?}", ping.error);
    let ping_result = ping.result.context("daemon.ping missing result")?;
    assert_eq!(ping_result["ok"], true);
    assert_eq!(ping_result["pid"], daemon_pid);
    assert_eq!(ping_result["project_id"], "win_pipe_fixture");
    assert_eq!(ping_result["revision"], 1);

    let mut persistent = RpcStream::connect(&socket_path)?;
    let p1 = persistent.call("daemon.ping", json!({}))?;
    assert_eq!(p1.result.unwrap()["ok"], true);
    let p2 = persistent.call("daemon.ping", json!({}))?;
    assert_eq!(p2.result.unwrap()["revision"], 1);
    drop(persistent);

    let duplicate = Command::new(&meditord_bin)
        .arg("--socket")
        .arg(&socket_path)
        .arg("--project")
        .arg(&project_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .context("failed to run duplicate meditord check")?;
    assert!(
        !duplicate.status.success(),
        "second meditord binding the same Named Pipe must fail"
    );

    let shutdown = call_rpc(&socket_path, "daemon.shutdown", json!({}))?;
    assert!(
        shutdown.error.is_none(),
        "daemon.shutdown error: {:?}",
        shutdown.error
    );
    assert_eq!(shutdown.result.unwrap()["ok"], true);
    let status = daemon.wait_exit()?;
    ensure!(status.success(), "meditord exited with {status}");
    Ok(())
}

#[test]
fn windows_named_pipe_mcp_bridge_tools_list_and_inspect_project_state() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project_path = create_minimal_fixture(dir.path())?;
    let socket_path = dir.path().join("mcp_bridge.sock");
    let meditord_bin = ensure_meditord_bin()?;

    let mut client = McpProcessClient::spawn(&socket_path, &project_path, &meditord_bin)?;

    let init = client.request(
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "windows-e2e-test", "version": "0.1.0" }
        }),
    )?;
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    client.send_notification("notifications/initialized", json!({}))?;

    let tools_resp = client.request("tools/list", json!({}))?;
    assert!(
        tools_resp.get("error").is_none(),
        "tools/list failed: {tools_resp}"
    );
    let tool_names: Vec<&str> = tools_resp["result"]["tools"]
        .as_array()
        .context("tools/list missing tools array")?
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(tool_names.len(), 17, "expected 17 MCP tools");
    assert!(tool_names.contains(&"inspect_project_state"));
    assert!(
        !tool_names.iter().any(|name| name.contains("accept")
            || name.contains("approve")
            || name.starts_with("human.")),
        "tools/list must never expose accept/approve/human tools: {tool_names:?}"
    );

    let call_resp = client.request(
        "tools/call",
        json!({
            "name": "inspect_project_state",
            "arguments": {}
        }),
    )?;
    assert!(
        call_resp.get("error").is_none(),
        "tools/call inspect_project_state failed: {call_resp}"
    );
    let call_result = &call_resp["result"];
    assert_eq!(call_result["isError"], false);
    let text = call_result["content"]
        .as_array()
        .context("content array missing")?
        .iter()
        .rev()
        .find(|b| b["type"] == "text")
        .and_then(|b| b["text"].as_str())
        .context("text block missing")?;
    let state: Value = serde_json::from_str(text)?;
    assert_eq!(state["project_id"], "win_pipe_fixture");
    assert_eq!(state["revision"], 1);
    assert_eq!(state["subtitle_count"], 1);
    assert!(
        state["state_digest"]
            .as_str()
            .is_some_and(|d| d.starts_with("sha256:")),
        "expected sha256 state_digest, got {state}"
    );

    client.close()?;
    Ok(())
}
