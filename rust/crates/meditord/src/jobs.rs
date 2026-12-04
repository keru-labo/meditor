//! Local media jobs (`run_local_media_job`): transcription, proxy generation, and honest unsupported reporting.

use crate::{
    media::{self, TimeBasis},
    tools::{ToolCallOutput, ToolError, parse_range_us},
};
use anyhow::{Context, Result, bail, ensure};
use meditor_core::{
    export::ffmpeg_on_path,
    project::{Caption, ProxyMetadata, SECOND, import_srt},
    proposal::{McpProposalService, RevisionNumber},
    sha256::sha256_file,
    transcription,
};
use serde_json::{Value, json};
use std::{
    env,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

pub(crate) fn handle_run_local_media_job(
    mcp: &mut McpProposalService<'_>,
    args: &Value,
) -> ToolCallOutput {
    if let Some(base_rev) = args.get("base_revision").and_then(Value::as_u64) {
        let current = mcp.current_revision().number;
        if RevisionNumber(base_rev) != current {
            return ToolCallOutput::err_json(
                ToolError::new(
                    "STALE_REFERENCE",
                    "参照した編集版が古いためローカルメディア処理を開始できません。",
                )
                .with_detail("expected_revision", json!(base_rev))
                .with_detail("current_revision", json!(current.0)),
            );
        }
    }

    let Some(job_kind) = args.get("job_kind").and_then(Value::as_str) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "run_local_media_job には job_kind (transcribe / generate_proxy / separate_audio) が必須です",
        ));
    };

    match job_kind {
        "transcribe" => run_transcribe_job(mcp, args),
        "generate_proxy" => run_generate_proxy_job(mcp, args),
        "separate_audio" => ToolCallOutput::err_json(
            ToolError::new(
                "UNSUPPORTED",
                "音声分離 (separate_audio) のローカルバックエンドはこの環境に実装されていないため実行できません。",
            )
            .with_detail("job_kind", json!("separate_audio"))
            .with_detail("status", json!("unsupported")),
        ),
        other => ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            format!("未対応の job_kind です: {other} (transcribe / generate_proxy / separate_audio)"),
        )),
    }
}

fn run_transcribe_job(mcp: &mut McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let overlap_policy = args
        .get("overlap_policy")
        .and_then(Value::as_str)
        .unwrap_or("ask");
    if !matches!(
        overlap_policy,
        "ask" | "keep_edited_subtitles" | "replace_all"
    ) {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            format!(
                "不正な overlap_policy です: {overlap_policy} (ask / keep_edited_subtitles / replace_all)"
            ),
        ));
    }

    let range_opt = match parse_range_us(args, "range_us") {
        Ok(r) => r,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let time_basis = match args.get("time_basis").and_then(Value::as_str) {
        None | Some("timeline") => TimeBasis::Timeline,
        Some("source") => TimeBasis::Source,
        Some(other) => {
            return ToolCallOutput::err_json(ToolError::new(
                "VALIDATION_FAILED",
                format!("不正な time_basis です: {other}"),
            ));
        }
    };

    let project = mcp.project().clone();
    let duration_us = mcp.duration_us();
    let ([req_start, req_end], [src_start, src_end]) =
        match media::resolve_range_us(&project, duration_us, time_basis, range_opt) {
            Ok(resolved) => resolved,
            Err(err) => {
                return ToolCallOutput::err_json(ToolError::new("OUT_OF_BOUNDS", err.to_string()));
            }
        };

    let target_track_id = args.get("target_track_id").and_then(Value::as_str);
    let (source_media_path, track_offset_us, resolved_track_label) = match target_track_id {
        Some(tid) if tid != "video" => {
            let Some(track) = project.audio.iter().find(|t| t.name == tid) else {
                return ToolCallOutput::err_json(ToolError::new(
                    "VALIDATION_FAILED",
                    format!("対象の音声トラックが見つかりません: {tid}"),
                ));
            };
            (track.path.clone(), track.offset_us, tid.to_owned())
        }
        Some(_) => (project.video.clone(), 0, "video".to_owned()),
        None => {
            if let Some(first) = project.audio.first() {
                (first.path.clone(), first.offset_us, first.name.clone())
            } else {
                (project.video.clone(), 0, "video".to_owned())
            }
        }
    };

    if !source_media_path.is_file() {
        return ToolCallOutput::err_json(ToolError::new(
            "MEDIA_UNAVAILABLE",
            format!(
                "文字起こし対象の音声ファイルが見つかりません: {}",
                source_media_path.display()
            ),
        ));
    }

    let engine_path = args
        .get("engine_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("MEDITOR_WHISPER_CLI")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });
    let model_path = args
        .get("model_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            env::var_os("MEDITOR_WHISPER_MODEL")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });

    let (Some(engine), Some(model)) = (engine_path, model_path) else {
        return ToolCallOutput::err_json(
            ToolError::new(
                "MEDIA_UNAVAILABLE",
                "ローカル文字起こしには whisper-cli とモデルファイル (engine_path/model_path または MEDITOR_WHISPER_CLI/MEDITOR_WHISPER_MODEL) が必要です。",
            )
            .with_detail("job_kind", json!("transcribe")),
        );
    };

    let workdir = match tempfile::tempdir() {
        Ok(d) => d,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new(
                "MEDIA_UNAVAILABLE",
                format!("文字起こし用一時フォルダーを作成できません: {err}"),
            ));
        }
    };
    let slice_wav = workdir.path().join("slice_16k.wav");
    let srt_out = workdir.path().join("result.srt");

    if let Err(err) = extract_mono_16k_slice(
        &source_media_path,
        (src_start - track_offset_us).max(0),
        (src_end - src_start).max(1),
        &slice_wav,
    ) {
        return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
    }

    if let Err(err) = transcription::transcribe(&engine, &model, &slice_wav, &srt_out) {
        return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
    }

    let raw_captions = match import_srt(&srt_out) {
        Ok(c) => c,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
        }
    };

    let job_id = mcp.allocate_job_id();
    let shifted_utterances: Vec<Caption> = raw_captions
        .into_iter()
        .enumerate()
        .map(|(i, mut cap)| {
            cap.id = format!("{job_id}_u{:03}", i + 1);
            cap.start_us = cap.start_us.saturating_add(req_start);
            cap.end_us = cap.end_us.saturating_add(req_start).min(req_end);
            cap.speaker = resolved_track_label.clone();
            cap
        })
        .filter(|cap| cap.start_us < cap.end_us)
        .collect();

    // Detect conflicts against edited subtitles overlapping the transcribed range.
    let clip = project.playback_range(duration_us);
    let conflicting: Vec<&Caption> = project
        .captions
        .iter()
        .filter(|cap| {
            let (tl_s, tl_e, _, _) = media::caption_times(&project, clip, cap);
            let overlaps = tl_s < req_end && tl_e > req_start;
            overlaps && project.edited_caption_ids.contains(&cap.id)
        })
        .collect();

    let conflicting_json: Vec<Value> = conflicting
        .iter()
        .map(|cap| {
            json!({
                "subtitle_id": cap.id,
                "speaker": cap.speaker,
                "start_us": cap.start_us,
                "end_us": cap.end_us,
                "text": cap.text,
            })
        })
        .collect();

    if !conflicting.is_empty() && overlap_policy == "ask" {
        return ToolCallOutput::ok_json(json!({
            "job_id": job_id,
            "job_kind": "transcribe",
            "host": "local-pc",
            "status": "needs_conflict_resolution",
            "overlap_policy": overlap_policy,
            "target_track_id": resolved_track_label,
            "range_us": [req_start, req_end],
            "conflicting_subtitles": conflicting_json,
            "generated_utterance_count": shifted_utterances.len(),
            "generated_utterances": shifted_utterances,
        }));
    }

    let final_utterances: Vec<Caption> =
        if overlap_policy == "keep_edited_subtitles" && !conflicting.is_empty() {
            shifted_utterances
                .into_iter()
                .filter(|utt| {
                    !conflicting.iter().any(|ed| {
                        let (tl_s, tl_e, _, _) = media::caption_times(&project, clip, ed);
                        utt.start_us < tl_e && utt.end_us > tl_s
                    })
                })
                .collect()
        } else {
            shifted_utterances
        };

    let result_id = format!("transcript_{job_id}");
    mcp.record_local_transcription(result_id.clone(), final_utterances.clone());

    ToolCallOutput::ok_json(json!({
        "job_id": job_id,
        "job_kind": "transcribe",
        "host": "local-pc",
        "status": "succeeded",
        "overlap_policy": overlap_policy,
        "target_track_id": resolved_track_label,
        "range_us": [req_start, req_end],
        "generated_result_id": result_id,
        "conflicting_subtitles": conflicting_json,
        "kept_edited_subtitles": if overlap_policy == "keep_edited_subtitles" { conflicting_json } else { Vec::new() },
        "generated_utterances": final_utterances,
    }))
}

fn run_generate_proxy_job(mcp: &mut McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let project = mcp.project().clone();
    if !project.video.is_file() {
        return ToolCallOutput::err_json(ToolError::new(
            "MEDIA_UNAVAILABLE",
            format!("元動画が見つかりません: {}", project.video.display()),
        ));
    }
    let width = args
        .get("width")
        .and_then(Value::as_u64)
        .map_or(640, |w| w.clamp(160, 1920) as u32);
    let crf = args
        .get("crf")
        .and_then(Value::as_u64)
        .map_or(28, |c| c.clamp(14, 40) as u8);

    let output_path = if let Some(raw) = args.get("output_path").and_then(Value::as_str) {
        PathBuf::from(raw)
    } else {
        let stem = project
            .video
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("video");
        let parent = project.video.parent().unwrap_or_else(|| Path::new("."));
        parent.join(format!("{stem}.proxy.mp4"))
    };

    let source_sha256 = match sha256_file(&project.video) {
        Ok(h) => h,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new(
                "MEDIA_UNAVAILABLE",
                format!("元動画のハッシュ計算に失敗しました: {err}"),
            ));
        }
    };
    let pts_origin_us = probe_pts_origin_us(&project.video).unwrap_or(0);

    if let Err(err) = generate_proxy_mp4(&project.video, &output_path, width, crf) {
        return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
    }

    let proxy_info = match media::probe_video_info(&output_path) {
        Ok(info) => info,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new("MEDIA_UNAVAILABLE", err.to_string()));
        }
    };

    let metadata = ProxyMetadata {
        source_sha256,
        width: proxy_info.width,
        height: proxy_info.height,
        codec: "libx264".to_owned(),
        crf,
        pts_origin_us,
    };
    let job_id = mcp.allocate_job_id();
    mcp.record_proxy(output_path.clone(), metadata.clone());

    ToolCallOutput::ok_json(json!({
        "job_id": job_id,
        "job_kind": "generate_proxy",
        "host": "local-pc",
        "status": "succeeded",
        "proxy_path": output_path.display().to_string(),
        "proxy_metadata": metadata,
    }))
}

fn extract_mono_16k_slice(
    input_path: &Path,
    start_us: i64,
    duration_us: i64,
    output_wav: &Path,
) -> Result<()> {
    let output = Command::new(ffmpeg_on_path()?)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        .args([
            "-ss",
            &media::seconds_str(start_us),
            "-t",
            &media::seconds_str(duration_us),
            "-i",
        ])
        .arg(input_path)
        .args([
            "-vn",
            "-ac",
            "1",
            "-ar",
            "16000",
            "-c:a",
            "pcm_s16le",
            "-f",
            "wav",
        ])
        .arg(output_wav)
        .stdin(Stdio::null())
        .output()
        .context("文字起こし用 16 kHz WAV 抽出に失敗しました")?;
    if !output.status.success() {
        bail!(
            "文字起こし用音声の変換に失敗しました: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(())
}

fn generate_proxy_mp4(source: &Path, destination: &Path, width: u32, crf: u8) -> Result<()> {
    let even_w = (width / 2).max(80) * 2;
    let output = Command::new(ffmpeg_on_path()?)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y", "-i"])
        .arg(source)
        .args([
            "-vf",
            &format!("scale={even_w}:-2"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            &crf.to_string(),
            "-g",
            "15",
            "-pix_fmt",
            "yuv420p",
            "-an",
            "-movflags",
            "+faststart",
        ])
        .arg(destination)
        .stdin(Stdio::null())
        .output()
        .context("プロキシ動画の生成に失敗しました")?;
    if !output.status.success() {
        bail!(
            "プロキシ動画の生成に失敗しました: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    ensure!(destination.is_file(), "プロキシ動画が出力されませんでした");
    Ok(())
}

fn probe_pts_origin_us(video_path: &Path) -> Result<i64> {
    let output = Command::new(media::ffprobe_on_path()?)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=start_time",
            "-of",
            "default=noprint_wrappers=1:nokey=1",
        ])
        .arg(video_path)
        .stdin(Stdio::null())
        .output()?;
    if !output.status.success() {
        return Ok(0);
    }
    let text = String::from_utf8_lossy(&output.stdout);
    let secs = text.trim().parse::<f64>().unwrap_or(0.0);
    Ok((secs * SECOND as f64).round() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meditor_core::{
        project::{Project, Track},
        proposal::EditingSession,
    };
    use std::fs;

    fn compile_simple_mock_whisper(dir: &Path) -> Result<PathBuf> {
        let bin = dir.join(format!("mock_whisper{}", env::consts::EXE_SUFFIX));
        let src = dir.join("mock_whisper.rs");
        fs::write(
            &src,
            r#"
use std::fs;
fn main() {
    fs::write(
        "transcript.srt",
        "1\n00:00:00,200 --> 00:00:00,900\nボス戦開始！\n\n",
    ).unwrap();
}
"#,
        )?;
        let out = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
            .args(["--edition", "2024"])
            .arg(&src)
            .arg("-o")
            .arg(&bin)
            .output()?;
        ensure!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        Ok(bin)
    }

    fn make_media_fixture(dir: &Path) -> Result<(PathBuf, PathBuf)> {
        let video = dir.join("src.mp4");
        let st = Command::new(ffmpeg_on_path()?)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=3:size=640x360:rate=30",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&video)
            .stdin(Stdio::null())
            .status()?;
        ensure!(st.success(), "failed to build fixture mp4");

        let wav = dir.join("voice.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav, spec)?;
        for i in 0..(3 * 48_000) {
            let t = i as f64 / 48_000.0;
            let s = ((2.0 * std::f64::consts::PI * 440.0 * t).sin() * 12_000.0) as i16;
            writer.write_sample(s)?;
            writer.write_sample(s)?;
        }
        writer.finalize()?;
        Ok((video, wav))
    }

    #[test]
    fn transcribe_detects_edited_subtitle_conflicts_proxy_records_metadata_and_separate_audio_is_unsupported()
    -> Result<()> {
        let dir = tempfile::tempdir()?;
        let (video, wav) = make_media_fixture(dir.path())?;
        let engine = compile_simple_mock_whisper(dir.path())?;
        let model = dir.path().join("model.bin");
        fs::write(&model, b"mock")?;

        let mut project = Project::new(
            video.clone(),
            vec![Track {
                path: wav,
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )?;
        project.captions.push(Caption {
            id: "sub_edited".into(),
            start_us: 1_100_000,
            end_us: 2_000_000,
            speaker: "voice".into(),
            text: "人手で直した字幕".into(),
        });
        project.edited_caption_ids.insert("sub_edited".into());

        let mut session = EditingSession::new(project, 3 * SECOND);
        let mut mcp = McpProposalService::new(&mut session);

        // 1. separate_audio returns honest structured UNSUPPORTED error
        let sep = handle_run_local_media_job(&mut mcp, &json!({ "job_kind": "separate_audio" }));
        assert!(sep.is_error);
        let sep_json: Value = serde_json::from_str(sep.content[0]["text"].as_str().unwrap())?;
        assert_eq!(sep_json["error"]["code"], "UNSUPPORTED");
        assert_eq!(sep_json["error"]["status"], "unsupported");

        // 2. transcribe with overlap_policy="ask" surfaces needs_conflict_resolution
        let ask = handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "transcribe",
                "target_track_id": "voice",
                "range_us": [1_000_000, 2_500_000],
                "overlap_policy": "ask",
                "engine_path": engine.to_str().unwrap(),
                "model_path": model.to_str().unwrap()
            }),
        );
        assert!(!ask.is_error);
        let ask_json: Value = serde_json::from_str(ask.content[0]["text"].as_str().unwrap())?;
        assert_eq!(ask_json["status"], "needs_conflict_resolution");
        assert_eq!(
            ask_json["conflicting_subtitles"][0]["subtitle_id"],
            "sub_edited"
        );
        // Generated utterance shifted by range_us[0] = 1_000_000 -> start 1_200_000
        assert_eq!(ask_json["generated_utterances"][0]["start_us"], 1_200_000);

        // 3. transcribe with replace_all succeeds and caches result
        let rep = handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "transcribe",
                "target_track_id": "voice",
                "range_us": [1_000_000, 2_500_000],
                "overlap_policy": "replace_all",
                "engine_path": engine.to_str().unwrap(),
                "model_path": model.to_str().unwrap()
            }),
        );
        assert!(!rep.is_error);
        let rep_json: Value = serde_json::from_str(rep.content[0]["text"].as_str().unwrap())?;
        assert_eq!(rep_json["status"], "succeeded");
        assert!(rep_json["generated_result_id"].as_str().is_some());
        assert_eq!(
            mcp.latest_local_transcription().unwrap()[0].text,
            "ボス戦開始！"
        );

        // 4. generate_proxy creates proxy MP4 and records source hash, params, and PTS origin
        let proxy_out = dir.path().join("custom_proxy.mp4");
        let proxy = handle_run_local_media_job(
            &mut mcp,
            &json!({
                "job_kind": "generate_proxy",
                "width": 320,
                "crf": 28,
                "output_path": proxy_out.to_str().unwrap()
            }),
        );
        assert!(!proxy.is_error);
        let proxy_json: Value = serde_json::from_str(proxy.content[0]["text"].as_str().unwrap())?;
        assert_eq!(proxy_json["status"], "succeeded");
        assert!(proxy_out.is_file());
        let meta = mcp.project().proxy_metadata.as_ref().unwrap();
        assert_eq!(meta.source_sha256, sha256_file(&video)?);
        assert_eq!(meta.width, 320);
        assert_eq!(meta.codec, "libx264");
        assert_eq!(meta.crf, 28);
        Ok(())
    }
}
