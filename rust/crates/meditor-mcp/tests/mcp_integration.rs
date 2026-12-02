//! End-to-end integration tests exercising the real `meditor-mcp` stdio binary
//! with automatic headless `meditord` startup and real FFmpeg-generated fixtures.

#![cfg(unix)]

use anyhow::{Context, Result, ensure};
use meditor_core::{
    export::ffmpeg_on_path,
    history::Edit,
    project::{Caption, Project, SECOND, Track},
};
use meditord::rpc::call_unix_rpc;
use serde_json::{Value, json};
use std::{
    env,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, ChildStdout, Command, Stdio},
    sync::Mutex,
};

struct McpProcessClient {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
    next_id: i64,
}

impl McpProcessClient {
    fn spawn(
        socket_path: &Path,
        project_path: &Path,
        meditord_bin: &Path,
        extra_args: &[&str],
    ) -> Result<Self> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_meditor-mcp"));
        cmd.arg("--socket")
            .arg(socket_path)
            .arg("--project")
            .arg(project_path)
            .arg("--meditord")
            .arg(meditord_bin)
            .arg("--shutdown-daemon-on-exit")
            .args(extra_args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        let mut child = cmd.spawn().context("failed to spawn meditor-mcp")?;
        let stdin = child.stdin.take().context("stdin missing")?;
        let stdout = BufReader::new(child.stdout.take().context("stdout missing")?);
        Ok(Self {
            child,
            stdin,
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
        self.stdin.write_all(encoded.as_bytes())?;
        self.stdin.flush()?;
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
        self.stdin.write_all(encoded.as_bytes())?;
        self.stdin.flush()?;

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

    fn call_tool(&mut self, name: &str, arguments: Value) -> Result<(Value, bool, Value)> {
        let resp = self.request(
            "tools/call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )?;
        ensure!(
            resp.get("error").is_none(),
            "unexpected JSON-RPC protocol error calling {name}: {resp}"
        );
        let result = resp["result"].clone();
        let is_error = result["isError"].as_bool().unwrap_or(false);
        let content = result["content"]
            .as_array()
            .context("CallToolResult.content missing")?;
        let text_block = content
            .iter()
            .rev()
            .find(|block| block["type"] == "text")
            .context("CallToolResult missing text content block")?;
        let parsed_json: Value = serde_json::from_str(
            text_block["text"]
                .as_str()
                .context("text block missing string")?,
        )?;
        Ok((parsed_json, is_error, result))
    }

    fn initialize(&mut self) -> Result<Value> {
        let init = self.request(
            "initialize",
            json!({
                "protocolVersion": "2025-03-26",
                "capabilities": {},
                "clientInfo": { "name": "integration-test", "version": "0.1.0" }
            }),
        )?;
        ensure!(
            init["result"]["protocolVersion"] == "2025-03-26",
            "expected protocolVersion 2025-03-26, got {init}"
        );
        self.send_notification("notifications/initialized", json!({}))?;
        let ping = self.request("ping", json!({}))?;
        ensure!(ping["result"] == json!({}), "ping must return empty object");
        Ok(init["result"].clone())
    }

    fn close(mut self) -> Result<()> {
        drop(self.stdin);
        let status = self.child.wait()?;
        ensure!(status.success(), "meditor-mcp exited with {status}");
        Ok(())
    }
}

fn ensure_meditord_bin() -> Result<PathBuf> {
    static BIN: Mutex<Option<PathBuf>> = Mutex::new(None);
    let mut cached = BIN.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(path) = cached.as_ref() {
        return Ok(path.clone());
    }

    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .join("Cargo.toml");
    let cargo = env::var_os("CARGO").unwrap_or_else(|| env!("CARGO").into());
    let mut cmd = Command::new(cargo);
    cmd.args([
        "build",
        "--manifest-path",
        manifest.to_str().context("non-UTF8 manifest path")?,
        "--locked",
        "--offline",
        "-p",
        "meditord",
        "--bin",
        "meditord",
        "--message-format=json",
    ]);
    if !cfg!(debug_assertions) {
        cmd.arg("--release");
    }

    let output = cmd
        .output()
        .context("failed to run cargo build for meditord")?;
    ensure!(
        output.status.success(),
        "failed to build meditord binary for integration test:\n{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let executable = String::from_utf8(output.stdout)
        .context("cargo build emitted non-UTF8 JSON output")?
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
        .context("cargo build did not report an executable path for meditord")?;

    ensure!(
        executable.is_file(),
        "meditord binary missing at {}",
        executable.display()
    );
    *cached = Some(executable.clone());
    Ok(executable)
}

/// Generates a 5s testsrc MP4 and a 5s 48kHz stereo WAV containing silence [0..1.5s),
/// a speech-like burst with clipping-level peaks [1.5..3.5s), and trailing silence [3.5..5.0s).
/// Subtitle `sub_104` intentionally starts 300ms early at 1.2s, and track gain is +3.52 dB (1.5x).
fn create_mcp_fixture(dir: &Path) -> Result<PathBuf> {
    let video_path = dir.join("boss_fight.mp4");
    let status = Command::new(ffmpeg_on_path()?)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "testsrc=duration=5:size=640x360:rate=30",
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
        "ffmpeg failed to synthesize testsrc video"
    );

    let wav_path = dir.join("voice_a.wav");
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(&wav_path, spec)?;
    for frame in 0..(5 * 48_000) {
        let t = frame as f64 / 48_000.0;
        let sample = if (1.5..3.5).contains(&t) {
            let carrier = (2.0 * std::f64::consts::PI * 220.0 * t).sin() * 0.65
                + (2.0 * std::f64::consts::PI * 520.0 * t).sin() * 0.35;
            let amp = if (2.0..2.6).contains(&t) {
                32_760.0
            } else {
                22_000.0
            };
            (carrier * amp).clamp(-32_767.0, 32_767.0).round() as i16
        } else {
            0
        };
        writer.write_sample(sample)?;
        writer.write_sample(sample)?;
    }
    writer.finalize()?;

    let mut project = Project::new(
        video_path,
        vec![Track {
            path: wav_path,
            name: "track_voice_a".into(),
            offset_us: 0,
            gain: 1.5,
        }],
    )?;
    project.captions.push(Caption {
        id: "sub_104".into(),
        start_us: 1_200_000,
        end_us: 3_500_000,
        speaker: "話者A".into(),
        text: "ここ絶対避けられないやつだ！".into(),
    });
    let project_path = dir.join("boss_fight.json");
    project.save(&project_path)?;
    Ok(project_path)
}

#[test]
fn full_mcp_perceive_propose_verify_submit_loop_over_stdio() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project_path = create_mcp_fixture(dir.path())?;
    let socket_path = dir.path().join("meditor.sock");
    let meditord_bin = ensure_meditord_bin()?;

    let mut client = McpProcessClient::spawn(&socket_path, &project_path, &meditord_bin, &[])?;
    client.initialize()?;

    let tools_resp = client.request("tools/list", json!({}))?;
    let tool_names: Vec<&str> = tools_resp["result"]["tools"]
        .as_array()
        .context("tools/list missing tools array")?
        .iter()
        .filter_map(|t| t["name"].as_str())
        .collect();
    assert_eq!(tool_names.len(), 14, "expected 14 Phase 1 MCP tools");
    assert!(
        !tool_names.iter().any(|name| name.contains("accept")),
        "tools/list must never expose any accept tool: {tool_names:?}"
    );
    let accept_attempt = client.request(
        "tools/call",
        json!({ "name": "accept_proposal", "arguments": { "proposal_id": "prop_001" } }),
    )?;
    assert!(
        accept_attempt.get("error").is_some(),
        "calling accept_proposal over MCP must be rejected at the protocol boundary"
    );

    let (state, is_err, _) = client.call_tool("inspect_project_state", json!({}))?;
    assert!(!is_err, "inspect_project_state failed: {state}");
    assert_eq!(state["project_id"], "boss_fight");
    assert_eq!(state["revision"], 1);
    let state_digest = state["state_digest"].as_str().unwrap().to_owned();
    let track_digest = state["tracks"][0]["digest"].as_str().unwrap().to_owned();

    let (window, is_err, _) = client.call_tool(
        "read_timeline_window",
        json!({ "range_us": [0, 5 * SECOND] }),
    )?;
    assert!(!is_err, "read_timeline_window failed: {window}");
    let sub_digest = window["subtitles"][0]["digest"]
        .as_str()
        .unwrap()
        .to_owned();

    let (transcription, is_err, _) =
        client.call_tool("read_transcription", json!({ "query": "避けられない" }))?;
    assert!(!is_err, "read_transcription failed: {transcription}");
    assert_eq!(transcription["utterances"].as_array().unwrap().len(), 1);

    let (wave, is_err, _) = client.call_tool(
        "analyze_waveform_and_speech",
        json!({
            "target": { "kind": "committed" },
            "time_basis": "timeline",
            "range_us": [0, 5 * SECOND],
            "track_id": "track_voice_a",
            "bin_ms": 25,
            "silence_threshold_dbfs": -45.0,
            "min_silence_ms": 250,
            "compare_subtitle_ids": ["sub_104"]
        }),
    )?;
    assert!(!is_err, "analyze_waveform_and_speech failed: {wave}");
    assert!(
        wave["bins"].as_array().unwrap().len() <= 200,
        "waveform bins must respect 200-bin cap"
    );
    let alignment = &wave["subtitle_alignment"][0];
    let detected_onset_us = alignment["nearest_speech_onset_us"]
        .as_i64()
        .context("missing nearest_speech_onset_us")?;
    let initial_onset_delta_us = alignment["onset_delta_us"]
        .as_i64()
        .context("missing onset_delta_us")?;
    assert!(
        (detected_onset_us - 1_500_000).abs() <= 50_000,
        "expected speech onset near 1.50s, got {detected_onset_us} us"
    );
    assert!(
        initial_onset_delta_us <= -250_000,
        "expected subtitle to start ~300ms early, got {initial_onset_delta_us} us"
    );

    let (loud_before, is_err, _) = client.call_tool(
        "measure_audio_loudness",
        json!({
            "target": { "kind": "committed" },
            "time_basis": "timeline",
            "range_us": [0, 5 * SECOND],
            "scope": ["mix", "track_voice_a"],
            "clipping_threshold_dbtp": -0.3
        }),
    )?;
    assert!(!is_err, "measure_audio_loudness failed: {loud_before}");
    assert!(
        loud_before["standard"]
            .as_str()
            .unwrap()
            .contains("BS.1770"),
        "loudness response must identify BS.1770 measurement standard"
    );
    let before_tp = loud_before["measurements"]["mix"]["true_peak_dbtp"]
        .as_f64()
        .unwrap();
    let before_clips = loud_before["measurements"]["mix"]["clipping_spans"]
        .as_array()
        .unwrap();
    assert!(
        before_tp > 0.0,
        "expected committed mix true peak > 0 dBTP, got {before_tp}"
    );
    assert!(
        !before_clips.is_empty(),
        "expected committed mix clipping spans to be detected"
    );

    let (proposal, is_err, _) = client.call_tool(
        "propose_edits",
        json!({
            "project_id": "boss_fight",
            "base_revision": 1,
            "expected_digests": {
                "timeline": state_digest,
                "subtitles": { "sub_104": sub_digest },
                "tracks": { "track_voice_a": track_digest }
            },
            "summary": "字幕 sub_104 の開始を発話立ち上がりへ合わせ、話者Aのゲインを下げて音割れを解消",
            "rationale": "発話立ち上がり 1.50s に対し字幕開始が 300ms 早く、True Peak が 0 dBTP を超過しているため補正",
            "operations": [
                {
                    "op": "subtitle.update",
                    "subtitle_id": "sub_104",
                    "start_us": detected_onset_us,
                    "end_us": 3_500_000
                },
                {
                    "op": "audio.set_track_gain",
                    "track_id": "track_voice_a",
                    "gain_db": -6.0
                }
            ]
        }),
    )?;
    assert!(!is_err, "propose_edits failed: {proposal}");
    let proposal_id = proposal["proposal_id"].as_str().unwrap().to_owned();
    assert_eq!(proposal["status"], "draft");

    let (loud_proposal, is_err, _) = client.call_tool(
        "measure_audio_loudness",
        json!({
            "target": { "kind": "proposal", "proposal_id": proposal_id },
            "time_basis": "timeline",
            "range_us": [0, 5 * SECOND],
            "scope": "mix",
            "clipping_threshold_dbtp": -0.3
        }),
    )?;
    assert!(!is_err, "proposal loudness failed: {loud_proposal}");
    let after_tp = loud_proposal["measurements"]["mix"]["true_peak_dbtp"]
        .as_f64()
        .unwrap();
    assert!(
        after_tp < -1.0,
        "expected proposal rendered true peak < -1.0 dBTP, got {after_tp}"
    );
    assert!(
        loud_proposal["measurements"]["mix"]["clipping_spans"]
            .as_array()
            .unwrap()
            .is_empty(),
        "proposal should have zero clipping spans"
    );

    let (compare, is_err, compare_raw) = client.call_tool(
        "compare_proposal_frames",
        json!({
            "proposal_id": proposal_id,
            "timestamps_us": [1_300_000],
            "width": 320,
            "format": "jpeg"
        }),
    )?;
    assert!(!is_err, "compare_proposal_frames failed: {compare}");
    assert_eq!(compare_raw["content"][0]["type"], "image");
    assert_eq!(compare["comparisons"][0]["subtitles_changed"], true);

    let (verified, is_err, _) = client.call_tool(
        "verify_proposal",
        json!({
            "proposal_id": proposal_id,
            "checks": [
                {
                    "kind": "loudness_target",
                    "range_us": [0, 5 * SECOND],
                    "scope": "mix",
                    "max_true_peak_dbtp": -1.0,
                    "clipping_threshold_dbtp": -0.3
                },
                {
                    "kind": "speech_onset_alignment",
                    "track_id": "track_voice_a",
                    "range_us": [0, 5 * SECOND],
                    "subtitle_ids": ["sub_104"],
                    "max_abs_onset_delta_ms": 60
                },
                {
                    "kind": "ffmpeg_graph_dryrun",
                    "range_us": [1_000_000, 3_600_000]
                }
            ]
        }),
    )?;
    assert!(!is_err, "verify_proposal failed: {verified}");
    assert_eq!(
        verified["overall_status"], "pass",
        "verify output: {verified}"
    );
    let evidence_id = verified["evidence_id"].as_str().unwrap().to_owned();
    let loudness_check = &verified["results"][0];
    assert!(loudness_check["before"]["true_peak_dbtp"].as_f64().unwrap() > 0.0);
    assert!(loudness_check["after"]["true_peak_dbtp"].as_f64().unwrap() <= -1.0);
    let onset_check = &verified["results"][1];
    assert!(
        onset_check["before"]["sub_104_onset_delta_ms"]
            .as_i64()
            .unwrap()
            <= -250
    );
    assert!(
        onset_check["after"]["sub_104_onset_delta_ms"]
            .as_i64()
            .unwrap()
            .abs()
            <= 60
    );

    let (submitted, is_err, _) = client.call_tool(
        "submit_proposal_for_review",
        json!({
            "proposal_id": proposal_id,
            "evidence_id": evidence_id,
            "review_note": "字幕開始を発話立ち上がりへ補正し、音割れを解消しました。",
            "focus_timestamps_us": [detected_onset_us, 2_100_000]
        }),
    )?;
    assert!(!is_err, "submit_proposal_for_review failed: {submitted}");
    assert_eq!(submitted["status"], "pending_review");

    let (status, is_err, _) =
        client.call_tool("get_review_status", json!({ "proposal_id": proposal_id }))?;
    assert!(!is_err, "get_review_status failed: {status}");
    assert_eq!(status["status"], "pending_review");
    assert_eq!(status["evidence_id"], evidence_id);
    assert_eq!(status["overall_verification_status"], "pass");

    let (state_after, is_err, _) = client.call_tool("inspect_project_state", json!({}))?;
    assert!(!is_err);
    assert_eq!(
        state_after["revision"], 1,
        "committed revision must stay 1 until a human accepts via check UI"
    );

    client.close()?;
    Ok(())
}

#[test]
fn mcp_enforces_atomic_validation_policy_denial_stale_reference_and_update_discard() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project_path = create_mcp_fixture(dir.path())?;
    let socket_path = dir.path().join("meditor_guard.sock");
    let meditord_bin = ensure_meditord_bin()?;

    let mut client = McpProcessClient::spawn(
        &socket_path,
        &project_path,
        &meditord_bin,
        &["--deny-video-frames"],
    )?;
    client.initialize()?;

    let (state, _, _) = client.call_tool("inspect_project_state", json!({}))?;
    let state_digest = state["state_digest"].as_str().unwrap().to_owned();

    let (denied, is_err, denied_raw) = client.call_tool(
        "inspect_video_frame",
        json!({ "timestamps_us": [1_500_000] }),
    )?;
    assert!(
        is_err,
        "frame inspection must fail when video frames are denied"
    );
    assert_eq!(denied["error"]["code"], "POLICY_DENIED");
    assert!(
        !denied_raw["content"]
            .as_array()
            .unwrap()
            .iter()
            .any(|b| b["type"] == "image"),
        "POLICY_DENIED must never leak an image block"
    );

    let (invalid, is_err, _) = client.call_tool(
        "propose_edits",
        json!({
            "base_revision": 1,
            "expected_digests": { "timeline": state_digest },
            "summary": "有効カット＋範囲外ゲイン",
            "operations": [
                { "op": "clip.set_range", "source_start_us": 1_000_000, "source_end_us": 4_000_000 },
                { "op": "audio.set_track_gain", "track_id": "track_voice_a", "gain_db": 99.0 }
            ]
        }),
    )?;
    assert!(is_err, "out-of-range gain must fail atomically");
    assert_eq!(invalid["error"]["code"], "VALIDATION_FAILED");
    assert_eq!(invalid["error"]["operation_index"], 1);
    let (still_rev1, _, _) = client.call_tool("inspect_project_state", json!({}))?;
    assert_eq!(still_rev1["revision"], 1);
    assert_eq!(still_rev1["clip"]["explicit_trim"], false);

    let (draft, is_err, _) = client.call_tool(
        "propose_edits",
        json!({
            "base_revision": 1,
            "expected_digests": { "timeline": state_digest },
            "summary": "初案",
            "operations": [
                { "op": "audio.set_track_gain", "track_id": "track_voice_a", "gain_db": -3.0 }
            ]
        }),
    )?;
    assert!(!is_err);
    let pid = draft["proposal_id"].as_str().unwrap().to_owned();

    let (updated, is_err, _) = client.call_tool(
        "update_proposal",
        json!({
            "proposal_id": pid,
            "base_revision": 1,
            "expected_digests": { "timeline": state_digest },
            "rationale": "さらに下げる",
            "operations": [
                { "op": "audio.set_track_gain", "track_id": "track_voice_a", "gain_db": -6.0 }
            ]
        }),
    )?;
    assert!(!is_err);
    assert_eq!(updated["proposal_version"], 2);

    let (discarded, is_err, _) = client.call_tool(
        "discard_proposal",
        json!({ "proposal_id": pid, "reason": "再作成" }),
    )?;
    assert!(!is_err);
    assert_eq!(discarded["status"], "discarded");

    // Advance revision through the human-only daemon RPC, then verify MCP receives STALE_REFERENCE.
    let direct = call_unix_rpc(
        &socket_path,
        "human.apply_direct_edit",
        json!({
            "edit": Edit::Caption {
                row: 0,
                id: "sub_104".into(),
                speaker: "話者A".into(),
                text: "手動更新済み".into(),
            }
        }),
    )?;
    assert_eq!(direct.result.unwrap()["revision"], 2);

    let (stale, is_err, _) = client.call_tool(
        "propose_edits",
        json!({
            "base_revision": 1,
            "expected_digests": { "timeline": state_digest },
            "summary": "古い前提の提案",
            "operations": [
                { "op": "audio.set_track_gain", "track_id": "track_voice_a", "gain_db": -6.0 }
            ]
        }),
    )?;
    assert!(is_err, "stale base_revision must fail");
    assert_eq!(stale["error"]["code"], "STALE_REFERENCE");
    assert_eq!(stale["error"]["current_revision"], 2);

    client.close()?;
    Ok(())
}
