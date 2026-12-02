//! End-to-end integration tests exercising `meditor-ui` (controller + real `--smoke-test` binary)
//! against a live `meditord` daemon and real FFmpeg-generated video/audio fixtures.

#![cfg(unix)]

use anyhow::{Context, Result, ensure};
use meditor_core::{
    export::ffmpeg_on_path,
    project::{Caption, Project, SECOND, Track},
    proposal::DataDisclosurePolicy,
};
use meditor_ui::{
    client::{DaemonClient, UnixDaemonTransport},
    controller::UiController,
    model::{AttachedContextView, PreviewTarget, RightTab},
};
use meditord::{LoadedDaemonSession, rpc::call_unix_rpc, spawn_daemon};
use serde_json::{Value, json};
use std::{
    env,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::Mutex,
};

static MEDITORD_BIN_LOCK: Mutex<Option<PathBuf>> = Mutex::new(None);

fn ensure_meditord_bin() -> Result<PathBuf> {
    let mut cache = MEDITORD_BIN_LOCK.lock().expect("meditord bin lock");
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
    let output = Command::new(env!("CARGO"))
        .args([
            "build",
            "--locked",
            "--manifest-path",
            manifest.to_str().context("manifest utf-8")?,
            "-p",
            "meditord",
            "--bin",
            "meditord",
            "--message-format=json-render-diagnostics",
        ])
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
        .filter(|msg| msg["reason"] == "compiler-artifact")
        .filter(|msg| msg["target"]["name"] == "meditord")
        .filter_map(|msg| msg["executable"].as_str().map(PathBuf::from))
        .next_back()
        .context("cargo did not report meditord executable")?;
    ensure!(bin_path.is_file(), "meditord binary missing");
    *cache = Some(bin_path.clone());
    Ok(bin_path)
}

fn create_ui_fixture(dir: &Path) -> Result<PathBuf> {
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
    ensure!(status.success(), "ffmpeg failed to generate fixture video");

    // 5s stereo 48kHz WAV: silence [0..1.5s), speech burst with clipping peak [1.5..3.5s), silence [3.5..5.0s).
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
            let wave = (2.0 * std::f64::consts::PI * 220.0 * t).sin() * 0.65
                + (2.0 * std::f64::consts::PI * 520.0 * t).sin() * 0.35;
            let amp = if (2.0..2.6).contains(&t) {
                32_760.0
            } else {
                22_000.0
            };
            (wave * amp).clamp(-32_767.0, 32_767.0).round() as i16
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
            gain: 1.5, // +3.52 dB -> clips during loud burst
        }],
    )?;
    project.captions.push(Caption {
        id: "sub_104".into(),
        start_us: 1_200_000, // 300ms early vs 1.5s speech onset
        end_us: 3_500_000,
        speaker: "話者A".into(),
        text: "ここ絶対避けられないやつだ！".into(),
    });
    let project_path = dir.join("boss_fight.json");
    project.save(&project_path)?;
    Ok(project_path)
}

fn call_mcp_json(socket: &Path, tool: &str, arguments: Value) -> Result<Value> {
    let resp = call_unix_rpc(
        socket,
        "mcp.tools.call",
        json!({ "name": tool, "arguments": arguments }),
    )?;
    ensure!(
        resp.error.is_none(),
        "RPC error for {tool}: {:?}",
        resp.error
    );
    let result = resp.result.context("missing result")?;
    ensure!(
        !result["isError"].as_bool().unwrap_or(false),
        "tool {tool} returned error: {result}"
    );
    let text = result["content"]
        .as_array()
        .context("missing content")?
        .iter()
        .rev()
        .find(|b| b["type"] == "text")
        .and_then(|b| b["text"].as_str())
        .context("missing text block")?;
    Ok(serde_json::from_str(text)?)
}

#[test]
fn ui_full_annotation_proposal_review_and_accept_flow() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project_path = create_ui_fixture(dir.path())?;
    let socket_path = dir.path().join("ui_flow.sock");
    let state = LoadedDaemonSession::open(&project_path, None, DataDisclosurePolicy::default())?;
    let mut daemon = spawn_daemon(state, socket_path.clone())?;

    let mut ui = UiController::new(DaemonClient::new(UnixDaemonTransport::new(
        socket_path.clone(),
    )));
    ui.refresh_all()?;

    // Item 1 & 2: header state + decoded JPEG frame + stepping
    assert_eq!(ui.state().project_id, "boss_fight");
    assert_eq!(ui.state().revision, 1);
    assert_eq!(ui.state().pending_proposal_count(), 0);
    assert_eq!(ui.state().open_annotation_count(), 0);
    let frame = ui.state().current_frame.as_ref().context("missing frame")?;
    assert!(frame.width > 0 && frame.height > 0);
    assert_eq!(ui.state().tracks.len(), 1);
    assert!(!ui.state().tracks[0].bins.is_empty());
    assert!(
        !ui.state().tracks[0].clipping_spans.is_empty(),
        "expected clipping ticks from measure_audio_loudness"
    );

    // Item 3 & 4: subtitle click selection -> auto onset_delta_us -> add_annotation + copyable request text
    ui.select_subtitle("sub_104")?;
    let onset_delta = match ui.state().annotation_context.as_ref().unwrap() {
        AttachedContextView::Subtitle(sub) => {
            assert_eq!(sub.subtitle_id, "sub_104");
            assert_eq!(sub.speaker, "話者A");
            sub.onset_delta_us
                .context("expected detected onset_delta_us")?
        }
        other => anyhow::bail!("expected subtitle context, got {other:?}"),
    };
    assert!(
        onset_delta < -100_000,
        "expected negative onset delta (subtitle starts early), got {onset_delta}"
    );
    let ann_sub_id = ui.submit_annotation("開始が早い")?;
    assert!(ui.state().last_request_context_text.contains(&ann_sub_id));
    assert!(ui.state().last_request_context_text.contains("sub_104"));

    // Item 3 & 4: waveform range drag selection -> auto LUFS/True Peak/clipping -> add_annotation
    ui.select_waveform_span("track_voice_a", 1_500_000, 3_200_000)?;
    match ui.state().annotation_context.as_ref().unwrap() {
        AttachedContextView::WaveformSpan(wave) => {
            assert_eq!(wave.track_id, "track_voice_a");
            assert!(
                wave.true_peak_dbtp > -0.3,
                "expected clipping true peak, got {}",
                wave.true_peak_dbtp
            );
            assert!(!wave.clipping_spans.is_empty());
        }
        other => anyhow::bail!("expected waveform context, got {other:?}"),
    }
    let ann_wave_id = ui.submit_annotation("この部分の声が割れている")?;
    assert_eq!(ui.state().open_annotation_count(), 2);

    // External agent reads annotations via MCP, proposes fixes, verifies PASS, submits for review
    let read_anns = call_mcp_json(
        &socket_path,
        "read_annotations",
        json!({ "status": "open" }),
    )?;
    assert_eq!(read_anns["annotations"].as_array().unwrap().len(), 2);

    let proj_state = call_mcp_json(&socket_path, "inspect_project_state", json!({}))?;
    let digest = proj_state["state_digest"].as_str().unwrap().to_owned();
    let prop = call_mcp_json(
        &socket_path,
        "propose_edits",
        json!({
            "base_revision": 1,
            "expected_digests": { "timeline": digest },
            "summary": "字幕 sub_104 の開始を 1.50s に合わせ、話者Aゲインを低減",
            "rationale": "発話立ち上がり補正と音割れ解消",
            "annotation_ids": [ann_sub_id, ann_wave_id],
            "operations": [
                { "op": "subtitle.update", "subtitle_id": "sub_104", "start_us": 1_500_000, "end_us": 3_500_000 },
                { "op": "audio.set_track_gain", "track_id": "track_voice_a", "gain_db": -6.0 }
            ]
        }),
    )?;
    let proposal_id = prop["proposal_id"].as_str().unwrap().to_owned();

    let verify = call_mcp_json(
        &socket_path,
        "verify_proposal",
        json!({
            "proposal_id": proposal_id,
            "checks": [
                {
                    "kind": "speech_onset_alignment",
                    "track_id": "track_voice_a",
                    "subtitle_ids": ["sub_104"],
                    "max_abs_onset_delta_ms": 100
                },
                {
                    "kind": "loudness_target",
                    "range_us": [0, 5 * SECOND],
                    "scope": "track_voice_a",
                    "max_true_peak_dbtp": -1.0
                }
            ]
        }),
    )?;
    assert_eq!(verify["overall_status"], "pass", "verify failed: {verify}");
    let evidence_id = verify["evidence_id"].as_str().unwrap().to_owned();

    let _ = call_mcp_json(
        &socket_path,
        "submit_proposal_for_review",
        json!({
            "proposal_id": proposal_id,
            "evidence_id": evidence_id,
            "review_note": "字幕開始と音割れを修正しました",
            "focus_timestamps_us": [1_500_000]
        }),
    )?;

    // Item 5: UI loads pending proposal with diffs + PASS badge, compares before/after at same playhead, accepts
    ui.refresh_all()?;
    assert_eq!(ui.state().pending_proposal_count(), 1);
    let selected_prop = ui.state().selected_proposal().context("missing proposal")?;
    assert_eq!(selected_prop.overall_badge, "PASS");
    assert_eq!(selected_prop.changes.len(), 2);
    assert!(
        selected_prop
            .evidence_checks
            .iter()
            .any(|c| !c.metric_diffs.is_empty()),
        "expected formatted before->after numeric diffs"
    );

    // Seek to 1.35s: active in committed (1.20-3.50s), inactive in proposal (1.50-3.50s)
    ui.seek_to(1_350_000)?;
    assert_eq!(
        ui.state().active_caption_text,
        "ここ絶対避けられないやつだ！"
    );
    ui.toggle_compare_proposal()?;
    assert_eq!(
        ui.state().preview_target,
        PreviewTarget::Proposal(proposal_id.clone())
    );
    assert_eq!(ui.state().playhead_us, 1_350_000);
    assert!(ui.state().active_caption_text.is_empty());

    // Jump to change target timestamp (1.50s) -> active in proposal
    let target_ts = ui.state().selected_proposal().unwrap().changes[0].target_timestamp_us;
    ui.jump_to_change(target_ts)?;
    assert_eq!(ui.state().playhead_us, 1_500_000);
    assert_eq!(
        ui.state().active_caption_text,
        "ここ絶対避けられないやつだ！"
    );

    // Accept proposal -> committed revision advances to 2 and annotations resolve
    let new_rev = ui.accept_selected_proposal()?;
    assert_eq!(new_rev, 2);
    assert_eq!(ui.state().revision, 2);
    assert_eq!(ui.state().open_annotation_count(), 0);
    assert_eq!(ui.state().captions[0].start_us, 1_500_000);
    assert!((ui.state().tracks[0].gain_db - (-6.0)).abs() < 0.05);

    daemon.stop();
    Ok(())
}

#[test]
fn ui_fine_adjust_direct_edits_reject_reannotate_and_stale_reference() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project_path = create_ui_fixture(dir.path())?;
    let socket_path = dir.path().join("ui_fine_adjust.sock");
    let state = LoadedDaemonSession::open(&project_path, None, DataDisclosurePolicy::default())?;
    let mut daemon = spawn_daemon(state, socket_path.clone())?;

    let mut ui = UiController::new(DaemonClient::new(UnixDaemonTransport::new(
        socket_path.clone(),
    )));
    ui.refresh_all()?;

    // Stage + verify + submit proposal 1 on rev 1
    let stage_proposal = |summary: &str, text: &str| -> Result<String> {
        let proj_state = call_mcp_json(&socket_path, "inspect_project_state", json!({}))?;
        let digest = proj_state["state_digest"].as_str().unwrap().to_owned();
        let rev = proj_state["revision"].as_u64().unwrap();
        let prop = call_mcp_json(
            &socket_path,
            "propose_edits",
            json!({
                "base_revision": rev,
                "expected_digests": { "timeline": digest },
                "summary": summary,
                "operations": [{ "op": "subtitle.update", "subtitle_id": "sub_104", "text": text }]
            }),
        )?;
        let pid = prop["proposal_id"].as_str().unwrap().to_owned();
        let ev = call_mcp_json(
            &socket_path,
            "verify_proposal",
            json!({ "proposal_id": pid, "checks": [{ "kind": "subtitle_overlap_and_layout" }] }),
        )?;
        let ev_id = ev["evidence_id"].as_str().unwrap().to_owned();
        let _ = call_mcp_json(
            &socket_path,
            "submit_proposal_for_review",
            json!({ "proposal_id": pid, "evidence_id": ev_id, "review_note": "確認" }),
        )?;
        Ok(pid)
    };

    let _prop1 = stage_proposal("案1", "案1テキスト")?;
    ui.refresh_all()?;
    assert_eq!(ui.state().pending_proposal_count(), 1);

    // Reject with refocus -> switches to Annotations tab without modifying committed revision
    ui.reject_selected_proposal("言い回しを変えたい", true)?;
    assert_eq!(ui.state().active_right_tab, RightTab::Annotations);
    assert_eq!(ui.state().revision, 1);

    // Stage proposal 2 on rev 1, then human applies fine-adjust edits -> rev advances -> proposal 2 becomes STALE_REFERENCE
    let _prop2 = stage_proposal("案2", "案2テキスト")?;
    ui.refresh_all()?;
    assert_eq!(ui.state().pending_proposal_count(), 1);

    // Item 6: Subtitle ±0.10s / ±0.05s nudges and text edit
    ui.select_subtitle("sub_104")?;
    let rev2 = ui.nudge_selected_caption(100_000, 0)?;
    assert_eq!(rev2, 2);
    assert_eq!(ui.state().captions[0].start_us, 1_300_000);

    let rev3 = ui.nudge_selected_caption(-50_000, 50_000)?;
    assert_eq!(rev3, 3);
    assert_eq!(ui.state().captions[0].start_us, 1_250_000);
    assert_eq!(ui.state().captions[0].end_us, 3_550_000);

    let rev4 = ui.update_selected_caption_text("人手で微調整した字幕")?;
    assert_eq!(rev4, 4);
    assert_eq!(ui.state().captions[0].text, "人手で微調整した字幕");

    // Item 6: Audio track ±0.5 dB gain nudge
    ui.select_waveform_span("track_voice_a", 1_500_000, 2_500_000)?;
    let before_db = ui.state().tracks[0].gain_db;
    let rev5 = ui.nudge_selected_track_gain(-0.5)?;
    assert_eq!(rev5, 5);
    assert!((ui.state().tracks[0].gain_db - (before_db - 0.5)).abs() < 0.05);

    // Attempting to accept prop2 (based on Rev 1) fails with STALE_REFERENCE and preserves Rev 5
    let err = ui.accept_selected_proposal().unwrap_err();
    assert!(
        err.to_string().contains("STALE_REFERENCE"),
        "expected STALE_REFERENCE, got {err:#}"
    );
    assert_eq!(ui.state().revision, 5);
    assert_eq!(ui.state().captions[0].text, "人手で微調整した字幕");

    daemon.stop();
    Ok(())
}

#[test]
fn meditor_ui_smoke_test_binary_exits_zero_and_fails_on_missing_project() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project_path = create_ui_fixture(dir.path())?;
    let socket_path = dir.path().join("smoke_bin.sock");
    let meditord_bin = ensure_meditord_bin()?;

    let ok_out = Command::new(env!("CARGO_BIN_EXE_meditor-ui"))
        .arg("--smoke-test")
        .arg(&project_path)
        .arg("--socket")
        .arg(&socket_path)
        .arg("--meditord")
        .arg(&meditord_bin)
        .stdin(Stdio::null())
        .output()
        .context("failed to run meditor-ui --smoke-test")?;

    let stdout = String::from_utf8_lossy(&ok_out.stdout);
    let stderr = String::from_utf8_lossy(&ok_out.stderr);
    ensure!(
        ok_out.status.success(),
        "meditor-ui --smoke-test failed ({}):\nstdout: {stdout}\nstderr: {stderr}",
        ok_out.status
    );
    ensure!(
        stdout.contains("SMOKE PASS: project=boss_fight"),
        "unexpected smoke output: {stdout}"
    );

    // Missing project must exit non-zero cleanly
    let missing_socket = dir.path().join("smoke_missing.sock");
    let fail_out = Command::new(env!("CARGO_BIN_EXE_meditor-ui"))
        .arg("--smoke-test")
        .arg(dir.path().join("does_not_exist.json"))
        .arg("--socket")
        .arg(&missing_socket)
        .arg("--meditord")
        .arg(&meditord_bin)
        .stdin(Stdio::null())
        .output()
        .context("failed to run meditor-ui --smoke-test with missing project")?;
    ensure!(
        !fail_out.status.success(),
        "expected non-zero exit for missing project"
    );

    Ok(())
}
