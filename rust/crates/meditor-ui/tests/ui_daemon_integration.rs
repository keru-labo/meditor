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
            gain: 1.5, // +3.52 dB so the burst clips.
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

    // At 1.35s the subtitle is active in committed (1.20-3.50s) and inactive in the proposal (1.50-3.50s).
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

    let target_ts = ui.state().selected_proposal().unwrap().changes[0].target_timestamp_us;
    ui.jump_to_change(target_ts)?;
    assert_eq!(ui.state().playhead_us, 1_500_000);
    assert_eq!(
        ui.state().active_caption_text,
        "ここ絶対避けられないやつだ！"
    );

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

    ui.reject_selected_proposal("言い回しを変えたい", true)?;
    assert_eq!(ui.state().active_right_tab, RightTab::Annotations);
    assert_eq!(ui.state().revision, 1);

    let _prop2 = stage_proposal("案2", "案2テキスト")?;
    ui.refresh_all()?;
    assert_eq!(ui.state().pending_proposal_count(), 1);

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

    ui.select_waveform_span("track_voice_a", 1_500_000, 2_500_000)?;
    let before_db = ui.state().tracks[0].gain_db;
    let rev5 = ui.nudge_selected_track_gain(-0.5)?;
    assert_eq!(rev5, 5);
    assert!((ui.state().tracks[0].gain_db - (before_db - 0.5)).abs() < 0.05);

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

#[test]
fn flow_b_autonomous_multi_clip_ripple_graph_canvas_verify_accept_and_mp4_export() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let video_path = dir.path().join("flow_b_src.mp4");
    // Solid dark-blue 6s 16:9 video so burned-in yellow subtitles are unambiguously detectable in pixels.
    let status = Command::new(ffmpeg_on_path()?)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            "color=0x102050:size=640x360:rate=30:duration=6",
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&video_path)
        .stdin(Stdio::null())
        .status()?;
    ensure!(status.success(), "failed to generate Flow B fixture video");

    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let voice_path = dir.path().join("voice.wav");
    let mut voice_writer = hound::WavWriter::create(&voice_path, spec)?;
    for frame in 0..(6 * 48_000) {
        let t = frame as f64 / 48_000.0;
        let sample = if (0.0..2.0).contains(&t) {
            ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 26_000.0).round() as i16
        } else if (4.0..6.0).contains(&t) {
            ((2.0 * std::f64::consts::PI * 520.0 * t).sin() * 26_000.0).round() as i16
        } else {
            0
        };
        voice_writer.write_sample(sample)?;
        voice_writer.write_sample(sample)?;
    }
    voice_writer.finalize()?;

    let game_path = dir.path().join("game.wav");
    let mut game_writer = hound::WavWriter::create(&game_path, spec)?;
    for frame in 0..(6 * 48_000) {
        let t = frame as f64 / 48_000.0;
        let sample = ((2.0 * std::f64::consts::PI * 220.0 * t).sin() * 6_000.0).round() as i16;
        game_writer.write_sample(sample)?;
        game_writer.write_sample(sample)?;
    }
    game_writer.finalize()?;

    let mut project = Project::new(
        video_path,
        vec![
            Track {
                path: voice_path,
                name: "track_voice_a".into(),
                offset_us: 0,
                gain: 1.4,
            },
            Track {
                path: game_path,
                name: "track_game".into(),
                offset_us: 0,
                gain: 0.8,
            },
        ],
    )?;
    project.captions.push(Caption {
        id: "sub_h1".into(),
        start_us: 200_000,
        end_us: 1_800_000,
        speaker: "話者A".into(),
        text: "HIGHLIGHT ONE".into(),
    });
    project.captions.push(Caption {
        id: "sub_h2".into(),
        start_us: 4_200_000,
        end_us: 5_800_000,
        speaker: "話者A".into(),
        text: "HIGHLIGHT TWO".into(),
    });
    let project_path = dir.path().join("flow_b.json");
    project.save(&project_path)?;

    let socket_path = dir.path().join("flow_b.sock");
    let state = LoadedDaemonSession::open(
        &project_path,
        Some("flow_b_proj".into()),
        DataDisclosurePolicy::default(),
    )?;
    let mut daemon = spawn_daemon(state, socket_path.clone())?;

    // 1. Agent perceives project state & initial loudness
    let state_json = call_mcp_json(&socket_path, "inspect_project_state", json!({}))?;
    assert_eq!(state_json["version"], 3);
    assert_eq!(state_json["revision"], 1);
    assert!(state_json.get("warnings").is_some());
    let digest = state_json["state_digest"].as_str().unwrap().to_owned();

    let loud_before = call_mcp_json(
        &socket_path,
        "measure_audio_loudness",
        json!({
            "target": { "kind": "committed" },
            "time_basis": "timeline",
            "range_us": [0, 2 * SECOND],
            "scope": "mix"
        }),
    )?;
    let before_lufs = loud_before["measurements"]["mix"]["integrated_lufs"]
        .as_f64()
        .unwrap();
    let voice_adjust_db = (-14.0 - before_lufs + 20.0 * 1.4_f64.log10()).clamp(-24.0, 6.0);

    // 2. Agent builds Flow B proposal: multi-clip assembly + ripple delete silence +
    //    track gains + alimiter node + 9:16 canvas + yellow speaker subtitle style
    let make_ops = |voice_gain_db: f64| {
        json!([
            {
                "op": "clip.add",
                "clip_id": "clip_h1",
                "source_start_us": 0,
                "source_end_us": 2 * SECOND,
                "timeline_start_us": 0
            },
            {
                "op": "clip.add",
                "clip_id": "clip_silence",
                "source_start_us": 2 * SECOND,
                "source_end_us": 4 * SECOND,
                "timeline_start_us": 2 * SECOND
            },
            {
                "op": "clip.add",
                "clip_id": "clip_h2",
                "source_start_us": 4 * SECOND,
                "source_end_us": 6 * SECOND,
                "timeline_start_us": 4 * SECOND
            },
            {
                "op": "clip.delete",
                "clip_id": "clip_silence",
                "ripple": true
            },
            {
                "op": "audio.set_track_gain",
                "track_id": "track_voice_a",
                "gain_db": voice_gain_db
            },
            {
                "op": "audio.set_track_gain",
                "track_id": "track_game",
                "gain_db": -12.0
            },
            {
                "op": "graph.upsert_node",
                "node_id": "node_mix_limiter",
                "target_track_id": "mix",
                "filter": "alimiter",
                "params": { "limit": -1.0, "attack": 5.0, "release": 50.0, "level": false }
            },
            {
                "op": "canvas.set_layout",
                "aspect_ratio": "9:16",
                "fit_mode": "cover",
                "crop_x": 0.5,
                "crop_y": 0.5,
                "background_color": [0, 0, 0]
            },
            {
                "op": "subtitle.set_style",
                "scope": "speaker",
                "speaker": "話者A",
                "font_size": 56,
                "text_color": [255, 240, 0],
                "outline_color": [0, 0, 0],
                "outline_width": 3
            }
        ])
    };

    let prop = call_mcp_json(
        &socket_path,
        "propose_edits",
        json!({
            "base_revision": 1,
            "expected_digests": { "timeline": digest },
            "summary": "Flow B: 見どころ構成 + 無音リップル削除 + -14 LUFS + 9:16 + 黄色字幕",
            "rationale": "2見どころを結合し無音を詰め、-14 LUFS・9:16縦動画へ整形",
            "operations": make_ops(voice_adjust_db)
        }),
    )?;
    let proposal_id = prop["proposal_id"].as_str().unwrap().to_owned();

    // Verify staged perception includes v3 filter_graph, multi-clip, and shifted subtitle
    let staged_win = call_mcp_json(
        &socket_path,
        "read_timeline_window",
        json!({
            "target": { "kind": "proposal", "proposal_id": proposal_id },
            "range_us": [0, 4 * SECOND],
            "include": ["clips", "subtitles", "audio_settings", "filter_graph"]
        }),
    )?;
    assert_eq!(staged_win["clips"].as_array().unwrap().len(), 2);
    assert_eq!(staged_win["clips"][1]["clip_id"], "clip_h2");
    assert_eq!(staged_win["clips"][1]["timeline_start_us"], 2 * SECOND);
    assert_eq!(staged_win["filter_graph"].as_array().unwrap().len(), 1);
    assert_eq!(staged_win["filter_graph"][0]["filter"], "alimiter");
    let shifted_sub2 = staged_win["subtitles"]
        .as_array()
        .unwrap()
        .iter()
        .find(|s| s["id"] == "sub_h2")
        .unwrap();
    assert_eq!(shifted_sub2["start_us"], 2_200_000);
    assert_eq!(shifted_sub2["style"]["text_color"], json!([255, 240, 0]));

    // 3. Agent runs verify_proposal (loudness_target + subtitle_overlap_and_layout + ffmpeg_graph_dryrun)
    let verify_checks = json!([
        {
            "kind": "loudness_target",
            "range_us": [0, 4 * SECOND],
            "scope": "mix",
            "target_integrated_lufs": -14.0,
            "tolerance_lu": 1.5,
            "max_true_peak_dbtp": -0.5
        },
        { "kind": "subtitle_overlap_and_layout" },
        { "kind": "ffmpeg_graph_dryrun", "range_us": [0, 4 * SECOND] }
    ]);
    let mut verified = call_mcp_json(
        &socket_path,
        "verify_proposal",
        json!({ "proposal_id": proposal_id, "checks": verify_checks }),
    )?;
    if verified["overall_status"] != "pass" {
        // Self-correction iteration using measured after_lufs (standard Flow B loop)
        let after_lufs = verified["results"][0]["after"]["integrated_lufs"]
            .as_f64()
            .unwrap();
        let refined_db = (voice_adjust_db + (-14.0 - after_lufs)).clamp(-24.0, 6.0);
        let _ = call_mcp_json(
            &socket_path,
            "update_proposal",
            json!({
                "proposal_id": proposal_id,
                "base_revision": 1,
                "expected_digests": { "timeline": digest },
                "rationale": "実測 LUFS に基づくゲイン再調整",
                "operations": make_ops(refined_db)
            }),
        )?;
        verified = call_mcp_json(
            &socket_path,
            "verify_proposal",
            json!({ "proposal_id": proposal_id, "checks": verify_checks }),
        )?;
    }
    assert_eq!(
        verified["overall_status"], "pass",
        "verify_proposal must PASS: {verified}"
    );
    let evidence_id = verified["evidence_id"].as_str().unwrap().to_owned();

    // 4. Submit proposal for human review
    let submitted = call_mcp_json(
        &socket_path,
        "submit_proposal_for_review",
        json!({
            "proposal_id": proposal_id,
            "evidence_id": evidence_id,
            "review_note": "Flow B 提案を確認してください",
            "focus_timestamps_us": [500_000, 2_500_000]
        }),
    )?;
    assert_eq!(submitted["status"], "pending_review");

    // 5. Human accepts through UiController path
    let mut ui = UiController::new(DaemonClient::new(UnixDaemonTransport::new(
        socket_path.clone(),
    )));
    ui.refresh_all()?;
    assert_eq!(ui.state().proposals.len(), 1);
    assert_eq!(ui.state().proposals[0].overall_badge, "PASS");
    let committed_rev = ui.accept_selected_proposal()?;
    assert_eq!(committed_rev, 2);

    // 6. Agent requests export (confirm_before_export) -> human approves via UiController
    let export_mp4 = dir.path().join("flow_b_final.mp4");
    let exp_req = call_mcp_json(
        &socket_path,
        "request_export",
        json!({
            "committed_revision": committed_rev,
            "output_path": export_mp4.to_str().unwrap(),
            "preset": "standard",
            "aspect_ratio": "9:16",
            "burn_subtitles": true,
            "approval_mode": "confirm_before_export"
        }),
    )?;
    assert_eq!(exp_req["status"], "pending_user_approval");
    assert!(!export_mp4.exists(), "export must wait for human approval");
    let export_job_id = exp_req["export_job_id"].as_str().unwrap().to_owned();

    ui.refresh_export_jobs()?;
    assert_eq!(ui.state().export_jobs.len(), 1);
    let finished_job = ui.approve_export_job(&export_job_id, None)?;
    assert_eq!(
        finished_job.status,
        meditor_core::proposal::ExportJobStatus::Succeeded,
        "export job failed: {:?}",
        finished_job.error
    );
    assert!(export_mp4.is_file(), "exported MP4 missing");

    // 7. Independently verify the exported MP4 artifact:
    // (a) 9:16 dimensions (720x1280) and ripple-shortened ~4.0s duration
    let probed = meditord::media::probe_video_info(&export_mp4)?;
    assert_eq!((probed.width, probed.height), (720, 1280));
    assert!(
        (3_600_000..=4_400_000).contains(&probed.duration_us),
        "expected ~4s ripple-trimmed MP4, got {} us",
        probed.duration_us
    );

    // (b) Burned-in yellow subtitle pixels at t = 2.8s (inside shifted sub_h2 [2.2s, 3.8s))
    let frame_png = dir.path().join("exported_frame.png");
    let frame_status = Command::new(ffmpeg_on_path()?)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-ss",
            "2.8",
            "-i",
        ])
        .arg(&export_mp4)
        .args(["-frames:v", "1"])
        .arg(&frame_png)
        .stdin(Stdio::null())
        .status()?;
    ensure!(
        frame_status.success(),
        "failed to extract exported MP4 frame"
    );
    let img = image::open(&frame_png)?.to_rgb8();
    assert_eq!((img.width(), img.height()), (720, 1280));
    let yellow_pixels = img
        .enumerate_pixels()
        .filter(|(_, y, p)| *y > 640 && p[0] > 200 && p[1] > 180 && p[2] < 80)
        .count();
    assert!(
        yellow_pixels > 50,
        "expected burned-in yellow subtitle pixels in lower half of 9:16 frame, found {yellow_pixels}"
    );

    // (c) Measured loudness of exported MP4 within target tolerance (-14.0 ± 1.5 LUFS, TP <= -0.5 dBTP)
    let loud_out = Command::new(ffmpeg_on_path()?)
        .args(["-hide_banner", "-nostdin", "-i"])
        .arg(&export_mp4)
        .args([
            "-af",
            "loudnorm=I=-14:TP=-1.0:LRA=11:print_format=json",
            "-f",
            "null",
            "-",
        ])
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        loud_out.status.success(),
        "loudnorm probe of exported MP4 failed"
    );
    let stderr = String::from_utf8_lossy(&loud_out.stderr);
    let json_start = stderr.rfind('{').context("loudnorm JSON missing")?;
    let json_end = stderr[json_start..]
        .find('}')
        .map(|o| json_start + o + 1)
        .context("loudnorm JSON incomplete")?;
    let ln: Value = serde_json::from_str(&stderr[json_start..json_end])?;
    let exported_lufs: f64 = ln["input_i"].as_str().unwrap().parse()?;
    let exported_tp: f64 = ln["input_tp"].as_str().unwrap().parse()?;
    assert!(
        (exported_lufs - (-14.0)).abs() <= 1.5,
        "exported MP4 integrated LUFS {exported_lufs:.2} outside -14.0 ± 1.5 LU"
    );
    assert!(
        exported_tp <= -0.5,
        "exported MP4 true peak {exported_tp:.2} dBTP exceeded -0.5 dBTP"
    );

    daemon.stop();
    Ok(())
}
