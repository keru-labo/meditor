#![cfg(any(unix, windows))]
#![forbid(unsafe_code)]

use anyhow::{Context, Result, bail, ensure};
use meditor_core::{
    export::ffmpeg_on_path,
    project::{Caption, Project, Track},
};
use meditord::{
    notifications::{
        ANNOTATION_REQUEST_NOTIFICATION_METHOD, EVENT_KIND_ANNOTATION_ADDED,
        EVENT_KIND_PROPOSAL_REJECTED,
    },
    rpc::call_rpc,
};
use serde_json::{Value, json};
use std::{
    env,
    io::{BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        Mutex,
        mpsc::{self, Receiver, RecvTimeoutError},
    },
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
        text: "通知統合テスト字幕".into(),
    });
    let project_path = dir.join("notif_fixture.json");
    project.save(&project_path)?;
    Ok(project_path)
}

struct DaemonProcess {
    socket_path: PathBuf,
    child: Option<Child>,
}

impl DaemonProcess {
    fn spawn(meditord_bin: &Path, socket_path: &Path, project_path: &Path) -> Result<Self> {
        let child = Command::new(meditord_bin)
            .arg("--socket")
            .arg(socket_path)
            .arg("--project")
            .arg(project_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .context("failed to spawn meditord subprocess")?;
        let mut proc = Self {
            socket_path: socket_path.to_path_buf(),
            child: Some(child),
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match call_rpc(socket_path, "daemon.ping", json!({})) {
                Ok(resp) if resp.error.is_none() => return Ok(proc),
                Ok(resp) => bail!("meditord ping returned error: {:?}", resp.error),
                Err(err) => {
                    if let Some(child) = proc.child.as_mut()
                        && let Some(status) = child.try_wait()?
                    {
                        let mut stderr = String::new();
                        if let Some(mut pipe) = child.stderr.take() {
                            let _ = pipe.read_to_string(&mut stderr);
                        }
                        bail!("meditord exited early ({status}): {stderr}");
                    }
                    if Instant::now() >= deadline {
                        bail!("timed out waiting for meditord to accept RPCs: {err:#}");
                    }
                    thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    fn shutdown(mut self) -> Result<()> {
        let resp = call_rpc(&self.socket_path, "daemon.shutdown", json!({}))?;
        ensure!(
            resp.error.is_none(),
            "daemon.shutdown returned error: {:?}",
            resp.error
        );
        if let Some(mut child) = self.child.take() {
            let status = child.wait()?;
            ensure!(status.success(), "meditord exited with {status}");
        }
        Ok(())
    }
}

impl Drop for DaemonProcess {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

struct McpAsyncClient {
    child: Option<Child>,
    stdin: Option<ChildStdin>,
    rx: Receiver<Result<Value, String>>,
    _reader_thread: thread::JoinHandle<()>,
    next_id: i64,
}

impl McpAsyncClient {
    fn spawn(socket_path: &Path, project_path: &Path, meditord_bin: &Path) -> Result<Self> {
        let mut child = Command::new(env!("CARGO_BIN_EXE_meditor-mcp"))
            .arg("--socket")
            .arg(socket_path)
            .arg("--project")
            .arg(project_path)
            .arg("--meditord")
            .arg(meditord_bin)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("failed to spawn meditor-mcp")?;
        let stdin = child.stdin.take().context("stdin missing")?;
        let stdout = child.stdout.take().context("stdout missing")?;
        let (tx, rx) = mpsc::channel();
        let reader_thread = thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line_res in reader.lines() {
                match line_res {
                    Ok(line) => {
                        if line.trim().is_empty() {
                            continue;
                        }
                        let item = serde_json::from_str::<Value>(&line)
                            .map_err(|err| format!("invalid JSON from meditor-mcp: {err}: {line}"));
                        if tx.send(item).is_err() {
                            break;
                        }
                    }
                    Err(err) => {
                        let _ = tx.send(Err(format!("stdout read error: {err}")));
                        break;
                    }
                }
            }
        });
        Ok(Self {
            child: Some(child),
            stdin: Some(stdin),
            rx,
            _reader_thread: reader_thread,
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

    fn send_request(&mut self, method: &str, params: Value) -> Result<i64> {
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
        Ok(id)
    }

    fn recv_next(&self, timeout: Duration) -> Result<Value> {
        match self.rx.recv_timeout(timeout) {
            Ok(Ok(val)) => Ok(val),
            Ok(Err(err)) => bail!("{err}"),
            Err(RecvTimeoutError::Timeout) => {
                bail!(
                    "timed out after {:?} waiting for meditor-mcp stdout",
                    timeout
                )
            }
            Err(RecvTimeoutError::Disconnected) => {
                bail!("meditor-mcp closed stdout unexpectedly")
            }
        }
    }

    fn assert_no_message(&self, duration: Duration) -> Result<()> {
        match self.rx.recv_timeout(duration) {
            Err(RecvTimeoutError::Timeout) => Ok(()),
            Ok(Ok(unexpected)) => bail!("expected no stdout message, but received: {unexpected}"),
            Ok(Err(err)) => bail!("stdout error while asserting silence: {err}"),
            Err(RecvTimeoutError::Disconnected) => {
                bail!("meditor-mcp closed stdout while asserting silence")
            }
        }
    }

    fn request_strict(&mut self, method: &str, params: Value, timeout: Duration) -> Result<Value> {
        let id = self.send_request(method, params)?;
        let resp = self.recv_next(timeout)?;
        ensure!(
            resp.get("id") == Some(&json!(id)),
            "expected immediate JSON-RPC response id={id} for {method}, got: {resp}"
        );
        Ok(resp)
    }

    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<(Value, bool)> {
        let resp = self.request_strict(
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
            Duration::from_secs(10),
        )?;
        ensure!(
            resp.get("error").is_none(),
            "unexpected protocol error calling {name}: {resp}"
        );
        let result = &resp["result"];
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let text = result["content"]
            .as_array()
            .context("content array missing")?
            .iter()
            .rev()
            .find(|b| b["type"] == "text")
            .and_then(|b| b["text"].as_str())
            .context("text content block missing")?;
        let parsed: Value = serde_json::from_str(text)?;
        Ok((parsed, is_error))
    }

    fn initialize(&mut self) -> Result<Value> {
        let init = self.request_strict(
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "notification-e2e-test", "version": "0.1.0" }
            }),
            Duration::from_secs(5),
        )?;
        ensure!(
            init["result"]["protocolVersion"] == "2025-03-26",
            "unexpected initialize response: {init}"
        );
        self.send_notification("notifications/initialized", json!({}))?;
        Ok(init["result"].clone())
    }

    fn recv_notification(&self, timeout: Duration) -> Result<Value> {
        let msg = self.recv_next(timeout)?;
        ensure!(
            msg.get("id").is_none(),
            "expected JSON-RPC notification without id, got: {msg}"
        );
        Ok(msg)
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

impl Drop for McpAsyncClient {
    fn drop(&mut self) {
        self.stdin.take();
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

#[test]
fn annotation_and_rejection_notifications_flow_only_after_initialize() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project_path = create_minimal_fixture(dir.path())?;
    let socket_path = dir.path().join("notif_flow.sock");
    let meditord_bin = ensure_meditord_bin()?;

    let daemon = DaemonProcess::spawn(&meditord_bin, &socket_path, &project_path)?;
    let mut client = McpAsyncClient::spawn(&socket_path, &project_path, &meditord_bin)?;

    // 1. Before `initialize`, the bridge must not subscribe or emit notifications.
    let pre_ping = client.request_strict("ping", json!({}), Duration::from_secs(5))?;
    assert_eq!(pre_ping["result"], json!({}));

    let daemon_ping_before = call_rpc(&socket_path, "daemon.ping", json!({}))?;
    assert_eq!(
        daemon_ping_before.result.unwrap()["annotation_subscribers"],
        0
    );

    let pre_ann = call_rpc(
        &socket_path,
        "human.add_annotation",
        json!({
            "target": { "kind": "subtitle", "subtitle_id": "sub_01" },
            "comment": "購読前の注釈",
            "attached_context": { "onset_delta_us": -150_000 }
        }),
    )?;
    assert!(pre_ann.error.is_none());
    let pre_ann_id = pre_ann.result.unwrap()["annotation_id"]
        .as_str()
        .context("pre annotation_id")?
        .to_owned();

    // Next stdout frame must be the ping response (no notification leaked before initialize).
    let verify_ping = client.request_strict("ping", json!({}), Duration::from_secs(5))?;
    assert_eq!(verify_ping["result"], json!({}));
    client.assert_no_message(Duration::from_millis(200))?;

    // 2. Complete MCP initialize; subscription must now be active on the daemon.
    let init_result = client.initialize()?;
    assert_eq!(
        init_result["capabilities"]["experimental"]["meditor"]["annotationRequestNotification"],
        ANNOTATION_REQUEST_NOTIFICATION_METHOD
    );
    let daemon_ping_after = call_rpc(&socket_path, "daemon.ping", json!({}))?;
    assert_eq!(
        daemon_ping_after.result.unwrap()["annotation_subscribers"],
        1
    );

    // 3. Adding an annotation from a separate IPC connection pushes a notification to MCP stdout.
    let post_ann = call_rpc(
        &socket_path,
        "human.add_annotation",
        json!({
            "target": { "kind": "subtitle", "subtitle_id": "sub_01" },
            "comment": "開始が早い",
            "attached_context": {
                "revision": 1,
                "subtitle_id": "sub_01",
                "onset_delta_us": -300_000,
                "frame_jpeg_base64": "AAAA_RAW_MEDIA_MUST_NOT_BE_SENT",
                "preview": "data:image/jpeg;base64,/9j/4AAQ"
            }
        }),
    )?;
    assert!(post_ann.error.is_none());
    let post_ann_id = post_ann.result.unwrap()["annotation_id"]
        .as_str()
        .context("post annotation_id")?
        .to_owned();

    let notif = client.recv_notification(Duration::from_secs(5))?;
    assert_eq!(notif["jsonrpc"], "2.0");
    assert!(notif.get("id").is_none());
    assert_eq!(notif["method"], ANNOTATION_REQUEST_NOTIFICATION_METHOD);
    let params = &notif["params"];
    assert_eq!(params["event_kind"], EVENT_KIND_ANNOTATION_ADDED);
    assert_eq!(params["project_id"], "notif_fixture");
    assert_eq!(params["annotation_id"], post_ann_id);
    assert_eq!(params["target_summary"], "subtitle:sub_01");
    assert_eq!(params["comment"], "開始が早い");
    assert_eq!(params["revision"], 1);
    assert_eq!(params["requires_human_approval"], true);
    let ctx_summary = params["attached_context_summary"]
        .as_object()
        .context("attached_context_summary must be object")?;
    assert_eq!(ctx_summary["onset_delta_us"], -300_000);
    assert!(!ctx_summary.contains_key("frame_jpeg_base64"));
    assert!(!ctx_summary.contains_key("preview"));

    // 4. Boundary & pull fallback remain intact (17 tools, no accept, read_annotations returns both).
    let tools_resp = client.request_strict("tools/list", json!({}), Duration::from_secs(5))?;
    let tool_names: Vec<&str> = tools_resp["result"]["tools"]
        .as_array()
        .context("tools array")?
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(tool_names.len(), 17, "EXPOSED_TOOLS must remain 17");
    assert!(
        !tool_names.iter().any(|name| name.contains("accept")
            || name.contains("approve")
            || name.starts_with("human.")),
        "accept/approve/human tools must never be exposed on MCP: {tool_names:?}"
    );

    let (pulled, is_err) = client.call_tool("read_annotations", json!({ "status": "open" }))?;
    assert!(!is_err, "read_annotations failed: {pulled}");
    let pulled_ids: Vec<&str> = pulled["annotations"]
        .as_array()
        .context("annotations array")?
        .iter()
        .filter_map(|a| a["annotation_id"].as_str())
        .collect();
    assert!(pulled_ids.contains(&pre_ann_id.as_str()));
    assert!(pulled_ids.contains(&post_ann_id.as_str()));

    // 5. Rejecting a proposal with a reason emits a distinct `proposal_rejected` notification.
    let (state, is_err) = client.call_tool("inspect_project_state", json!({}))?;
    assert!(!is_err);
    let digest = state["state_digest"].as_str().unwrap().to_owned();

    let (draft, is_err) = client.call_tool(
        "propose_edits",
        json!({
            "base_revision": 1,
            "expected_digests": { "timeline": digest },
            "summary": "字幕開始を 0.50s へ補正",
            "rationale": "注釈への対応",
            "annotation_ids": [post_ann_id],
            "operations": [
                {
                    "op": "subtitle.update",
                    "subtitle_id": "sub_01",
                    "start_us": 500_000,
                    "end_us": 1_500_000
                }
            ]
        }),
    )?;
    assert!(!is_err, "propose_edits failed: {draft}");
    let proposal_id = draft["proposal_id"].as_str().unwrap().to_owned();

    let (verified, is_err) = client.call_tool(
        "verify_proposal",
        json!({
            "proposal_id": proposal_id,
            "checks": [{ "kind": "subtitle_overlap_and_layout" }]
        }),
    )?;
    assert!(!is_err, "verify_proposal failed: {verified}");
    let evidence_id = verified["evidence_id"].as_str().unwrap().to_owned();

    let (submitted, is_err) = client.call_tool(
        "submit_proposal_for_review",
        json!({
            "proposal_id": proposal_id,
            "evidence_id": evidence_id,
            "review_note": "確認してください",
            "focus_timestamps_us": [500_000]
        }),
    )?;
    assert!(!is_err, "submit_proposal_for_review failed: {submitted}");

    let rejected = call_rpc(
        &socket_path,
        "human.reject_proposal",
        json!({
            "proposal_id": proposal_id,
            "reason": "あと 100ms 後ろに調整してください"
        }),
    )?;
    assert!(
        rejected.error.is_none(),
        "human.reject_proposal failed: {:?}",
        rejected.error
    );

    let rej_notif = client.recv_notification(Duration::from_secs(5))?;
    assert_eq!(rej_notif["jsonrpc"], "2.0");
    assert!(rej_notif.get("id").is_none());
    assert_eq!(rej_notif["method"], ANNOTATION_REQUEST_NOTIFICATION_METHOD);
    let rej_params = &rej_notif["params"];
    assert_eq!(rej_params["event_kind"], EVENT_KIND_PROPOSAL_REJECTED);
    assert_eq!(rej_params["project_id"], "notif_fixture");
    assert_eq!(rej_params["proposal_id"], proposal_id);
    assert_eq!(rej_params["annotation_id"], post_ann_id);
    assert_eq!(rej_params["annotation_ids"], json!([post_ann_id]));
    assert_eq!(rej_params["comment"], "あと 100ms 後ろに調整してください");
    assert_eq!(rej_params["revision"], 1);
    assert_eq!(rej_params["requires_human_approval"], true);
    assert_eq!(
        rej_params["attached_context_summary"]["proposal_id"],
        proposal_id
    );

    client.close()?;
    daemon.shutdown()?;
    Ok(())
}

#[test]
fn bridge_survives_daemon_restart_and_reconnects_subscription() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project_path = create_minimal_fixture(dir.path())?;
    let socket_path = dir.path().join("notif_reconnect.sock");
    let meditord_bin = ensure_meditord_bin()?;

    let daemon1 = DaemonProcess::spawn(&meditord_bin, &socket_path, &project_path)?;
    let mut client = McpAsyncClient::spawn(&socket_path, &project_path, &meditord_bin)?;
    client.initialize()?;

    let ann1 = call_rpc(
        &socket_path,
        "human.add_annotation",
        json!({
            "target": { "kind": "subtitle", "subtitle_id": "sub_01" },
            "comment": "再起動前の注釈",
            "attached_context": {}
        }),
    )?;
    assert!(ann1.error.is_none());
    let notif1 = client.recv_notification(Duration::from_secs(5))?;
    assert_eq!(notif1["params"]["comment"], "再起動前の注釈");

    // Shut down daemon #1; the MCP bridge process must remain alive.
    daemon1.shutdown()?;
    let still_alive = client.request_strict("ping", json!({}), Duration::from_secs(5))?;
    assert_eq!(still_alive["result"], json!({}));

    // Start daemon #2 on the same endpoint and wait for the bridge's backoff reconnect.
    let daemon2 = DaemonProcess::spawn(&meditord_bin, &socket_path, &project_path)?;
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        let ping = call_rpc(&socket_path, "daemon.ping", json!({}))?;
        let count = ping
            .result
            .as_ref()
            .and_then(|r| r["annotation_subscribers"].as_u64())
            .unwrap_or(0);
        if count >= 1 {
            break;
        }
        if Instant::now() >= deadline {
            bail!("timed out waiting for meditor-mcp to reconnect annotation subscription");
        }
        thread::sleep(Duration::from_millis(50));
    }

    let ann2 = call_rpc(
        &socket_path,
        "human.add_annotation",
        json!({
            "target": { "kind": "subtitle", "subtitle_id": "sub_01" },
            "comment": "再接続後の注釈",
            "attached_context": {}
        }),
    )?;
    assert!(ann2.error.is_none());
    let notif2 = client.recv_notification(Duration::from_secs(5))?;
    assert_eq!(notif2["method"], ANNOTATION_REQUEST_NOTIFICATION_METHOD);
    assert_eq!(notif2["params"]["event_kind"], EVENT_KIND_ANNOTATION_ADDED);
    assert_eq!(notif2["params"]["comment"], "再接続後の注釈");

    client.close()?;
    daemon2.shutdown()?;
    Ok(())
}
