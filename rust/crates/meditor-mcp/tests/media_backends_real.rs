//! Real-engine integration tests for `run_local_media_job` (`diarize` and `separate_audio`)
//! backed by sherpa-onnx v2.0.3.
//!
//! Both tests are `#[ignore]` and panic explicitly when required `MEDITOR_TEST_*` environment
//! variables are unset or point to missing files, so CI misconfiguration cannot silently pass.

use anyhow::{Context, Result, ensure};
use meditor_core::{
    export::ffmpeg_on_path,
    project::{Project, Track},
    proposal::DataDisclosurePolicy,
};
use meditord::{LoadedDaemonSession, tools::ToolCallOutput};
use serde_json::{Value, json};
use std::{
    env, fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};
use tempfile::TempDir;

struct WavStats {
    sample_rate: u32,
    channels: u16,
    duration_secs: f64,
    rms_i16: f64,
    channel0: Vec<f64>,
}

fn require_env_file(var: &str) -> PathBuf {
    let raw = env::var_os(var)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| panic!("required environment variable {var} is not set"));
    let path = PathBuf::from(raw);
    assert!(
        path.is_file(),
        "file referenced by {var} does not exist: {}",
        path.display()
    );
    path
}

fn parse_tool_json(output: &ToolCallOutput) -> Result<Value> {
    let text = output
        .content
        .iter()
        .rev()
        .find(|block| block["type"] == "text")
        .and_then(|block| block["text"].as_str())
        .context("tool output missing text block")?;
    serde_json::from_str(text).with_context(|| format!("invalid tool output JSON: {text}"))
}

fn wav_duration_secs(path: &Path) -> Result<f64> {
    let reader = hound::WavReader::open(path)
        .with_context(|| format!("failed to open WAV header: {}", path.display()))?;
    let spec = reader.spec();
    ensure!(
        spec.channels > 0 && spec.sample_rate > 0,
        "invalid WAV spec"
    );
    let frames = f64::from(reader.len()) / f64::from(spec.channels);
    Ok(frames / f64::from(spec.sample_rate))
}

fn read_wav_stats(path: &Path) -> Result<WavStats> {
    let mut reader = hound::WavReader::open(path)
        .with_context(|| format!("failed to open WAV: {}", path.display()))?;
    let spec = reader.spec();
    ensure!(
        spec.channels > 0 && spec.sample_rate > 0,
        "invalid WAV spec"
    );
    ensure!(
        spec.sample_format == hound::SampleFormat::Int && spec.bits_per_sample == 16,
        "expected 16-bit integer PCM WAV at {}, got {:?} {}-bit",
        path.display(),
        spec.sample_format,
        spec.bits_per_sample
    );

    let channels = usize::from(spec.channels);
    let mut sum_sq = 0.0_f64;
    let mut sample_count = 0_usize;
    let mut channel0 = Vec::with_capacity(reader.len() as usize / channels);
    for (idx, sample) in reader.samples::<i16>().enumerate() {
        let val = f64::from(sample?);
        sum_sq += val * val;
        sample_count += 1;
        if idx % channels == 0 {
            channel0.push(val);
        }
    }
    ensure!(sample_count > 0, "WAV has no samples: {}", path.display());
    let frames = sample_count / channels;
    let duration_secs = frames as f64 / f64::from(spec.sample_rate);
    let rms_i16 = (sum_sq / sample_count as f64).sqrt();
    Ok(WavStats {
        sample_rate: spec.sample_rate,
        channels: spec.channels,
        duration_secs,
        rms_i16,
        channel0,
    })
}

fn pearson_correlation(a: &[f64], b: &[f64]) -> f64 {
    let n = a.len().min(b.len());
    if n == 0 {
        return f64::NAN;
    }
    let mean_a = a[..n].iter().sum::<f64>() / n as f64;
    let mean_b = b[..n].iter().sum::<f64>() / n as f64;
    let mut cov = 0.0_f64;
    let mut var_a = 0.0_f64;
    let mut var_b = 0.0_f64;
    for (&x, &y) in a[..n].iter().zip(&b[..n]) {
        let dx = x - mean_a;
        let dy = y - mean_b;
        cov += dx * dy;
        var_a += dx * dx;
        var_b += dy * dy;
    }
    let denom = (var_a * var_b).sqrt();
    if denom == 0.0 { f64::NAN } else { cov / denom }
}

fn open_mixture_session(wav_path: &Path) -> Result<(TempDir, LoadedDaemonSession)> {
    let dir = tempfile::tempdir()?;
    let wav_secs = wav_duration_secs(wav_path)?;
    let video_secs = (wav_secs.ceil() as u64).max(2) + 1;
    let video_path = dir.path().join("real_media_video.mp4");
    let testsrc = format!("testsrc=duration={video_secs}:size=160x90:rate=2");
    let status = Command::new(ffmpeg_on_path()?)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &testsrc,
            "-c:v",
            "libx264",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(&video_path)
        .stdin(Stdio::null())
        .status()
        .context("failed to invoke ffmpeg for test video")?;
    ensure!(status.success(), "ffmpeg failed to synthesize test video");

    let mut project = Project::new(
        video_path,
        vec![Track {
            path: wav_path.to_path_buf(),
            name: "mixture".into(),
            offset_us: 0,
            gain: 1.0,
        }],
    )?;
    let project_path = dir.path().join("real_media_project.json");
    project.save(&project_path)?;
    let daemon = LoadedDaemonSession::open(
        &project_path,
        Some("real_media".into()),
        DataDisclosurePolicy::default(),
    )?;
    Ok((dir, daemon))
}

fn compile_four_utterance_mock_whisper(dir: &Path) -> Result<PathBuf> {
    let bin = dir.join(format!("real_test_mock_whisper{}", env::consts::EXE_SUFFIX));
    let src = dir.join("real_test_mock_whisper.rs");
    fs::write(
        &src,
        r#"
use std::fs;
fn main() {
    fs::write(
        "transcript.srt",
        concat!(
            "1\n00:00:00,500 --> 00:00:06,000\nutterance_00\n\n",
            "2\n00:00:07,500 --> 00:00:10,000\nutterance_01\n\n",
            "3\n00:00:14,500 --> 00:00:16,500\nutterance_02\n\n",
            "4\n00:00:28,200 --> 00:00:29,200\nutterance_03\n\n",
        ),
    )
    .unwrap();
}
"#,
    )?;
    let out = Command::new(env::var_os("RUSTC").unwrap_or_else(|| "rustc".into()))
        .args(["--edition", "2024"])
        .arg(&src)
        .arg("-o")
        .arg(&bin)
        .output()
        .context("failed to compile mock whisper")?;
    ensure!(
        out.status.success(),
        "failed to compile mock whisper: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(bin)
}

#[test]
#[ignore = "requires real sherpa-onnx diarization engine and models via MEDITOR_TEST_* env vars"]
fn real_diarize_assigns_four_speakers_to_seeded_utterances() -> Result<()> {
    let diarize_cli = require_env_file("MEDITOR_TEST_DIARIZE_CLI");
    let seg_model = require_env_file("MEDITOR_TEST_SEGMENTATION_MODEL");
    let emb_model = require_env_file("MEDITOR_TEST_EMBEDDING_MODEL");
    let diarization_wav = require_env_file("MEDITOR_TEST_DIARIZATION_WAV");

    let (dir, mut daemon) = open_mixture_session(&diarization_wav)?;
    let whisper_bin = compile_four_utterance_mock_whisper(dir.path())?;
    let whisper_model = dir.path().join("mock_whisper.bin");
    fs::write(&whisper_model, b"mock")?;

    let tr_out = daemon.handle_mcp_tool_call(
        "run_local_media_job",
        &json!({
            "job_kind": "transcribe",
            "target_track_id": "mixture",
            "overlap_policy": "replace_all",
            "engine_path": whisper_bin.to_str().context("non-UTF8 whisper path")?,
            "model_path": whisper_model.to_str().context("non-UTF8 model path")?,
        }),
    );
    let tr_json = parse_tool_json(&tr_out)?;
    ensure!(!tr_out.is_error, "transcribe job failed: {tr_json}");
    assert_eq!(tr_json["status"], "succeeded");
    assert_eq!(
        tr_json["generated_utterances"]
            .as_array()
            .context("generated_utterances missing")?
            .len(),
        4
    );

    let diarize_out = daemon.handle_mcp_tool_call(
        "run_local_media_job",
        &json!({
            "job_kind": "diarize",
            "target_track_id": "mixture",
            "num_speakers": 4,
            "diarize_engine_path": diarize_cli.to_str().context("non-UTF8 diarize CLI path")?,
            "segmentation_model_path": seg_model.to_str().context("non-UTF8 seg model path")?,
            "embedding_model_path": emb_model.to_str().context("non-UTF8 emb model path")?,
        }),
    );
    let diarize_json = parse_tool_json(&diarize_out)?;
    ensure!(!diarize_out.is_error, "diarize job failed: {diarize_json}");
    assert_eq!(diarize_json["job_kind"], "diarize");
    assert_eq!(diarize_json["host"], "local-pc");
    assert_eq!(diarize_json["status"], "succeeded");

    let speaker_count = diarize_json["speaker_count"]
        .as_u64()
        .context("speaker_count missing")?;
    let segments = diarize_json["diarized_segments"]
        .as_array()
        .context("diarized_segments missing")?;
    let utterances = diarize_json["generated_utterances"]
        .as_array()
        .context("generated_utterances missing")?;
    let assigned_speakers: Vec<&str> = utterances
        .iter()
        .map(|u| u["speaker"].as_str().unwrap_or("<missing>"))
        .collect();

    println!(
        "real diarize: speaker_count={speaker_count}, segment_count={}, assigned_speakers={assigned_speakers:?}",
        segments.len()
    );
    for seg in segments {
        println!(
            "  segment: {:.3} -- {:.3} {}",
            seg["start_us"].as_i64().unwrap_or(0) as f64 / 1_000_000.0,
            seg["end_us"].as_i64().unwrap_or(0) as f64 / 1_000_000.0,
            seg["speaker"].as_str().unwrap_or("<missing>"),
        );
    }

    assert_eq!(speaker_count, 4);
    assert_eq!(
        assigned_speakers,
        vec!["speaker_00", "speaker_01", "speaker_02", "speaker_03"]
    );
    Ok(())
}

#[test]
#[ignore = "requires real sherpa-onnx source separation engine and models via MEDITOR_TEST_* env vars"]
fn real_separate_audio_produces_distinct_stereo_stems_and_registers_tracks() -> Result<()> {
    let separation_cli = require_env_file("MEDITOR_TEST_SEPARATION_CLI");
    let vocals_model = require_env_file("MEDITOR_TEST_SPLEETER_VOCALS");
    let accompaniment_model = require_env_file("MEDITOR_TEST_SPLEETER_ACCOMPANIMENT");
    let separation_wav = require_env_file("MEDITOR_TEST_SEPARATION_WAV");

    let input_duration_secs = wav_duration_secs(&separation_wav)?;
    let (dir, mut daemon) = open_mixture_session(&separation_wav)?;
    let output_dir = dir.path().join("stems_out");

    let sep_out = daemon.handle_mcp_tool_call(
        "run_local_media_job",
        &json!({
            "job_kind": "separate_audio",
            "target_track_id": "mixture",
            "separation_engine_path": separation_cli.to_str().context("non-UTF8 separation CLI path")?,
            "vocals_model_path": vocals_model.to_str().context("non-UTF8 vocals model path")?,
            "accompaniment_model_path": accompaniment_model.to_str().context("non-UTF8 accompaniment model path")?,
            "output_dir": output_dir.to_str().context("non-UTF8 output_dir path")?,
        }),
    );
    let sep_json = parse_tool_json(&sep_out)?;
    ensure!(!sep_out.is_error, "separate_audio job failed: {sep_json}");
    assert_eq!(sep_json["job_kind"], "separate_audio");
    assert_eq!(sep_json["host"], "local-pc");
    assert_eq!(sep_json["status"], "succeeded");

    let stems = sep_json["stems"].as_array().context("stems missing")?;
    let vocals_entry = stems
        .iter()
        .find(|s| s["kind"] == "vocals")
        .context("vocals stem missing")?;
    let accomp_entry = stems
        .iter()
        .find(|s| s["kind"] == "accompaniment")
        .context("accompaniment stem missing")?;
    assert_eq!(vocals_entry["track_name"], "mixture_vocals");
    assert_eq!(accomp_entry["track_name"], "mixture_accompaniment");

    let vocals_path = PathBuf::from(
        vocals_entry["path"]
            .as_str()
            .context("vocals path missing")?,
    );
    let accomp_path = PathBuf::from(
        accomp_entry["path"]
            .as_str()
            .context("accompaniment path missing")?,
    );
    assert!(
        vocals_path.is_file(),
        "vocals stem file missing: {}",
        vocals_path.display()
    );
    assert!(
        accomp_path.is_file(),
        "accompaniment stem file missing: {}",
        accomp_path.display()
    );

    let vocals = read_wav_stats(&vocals_path)?;
    let accomp = read_wav_stats(&accomp_path)?;
    let corr = pearson_correlation(&vocals.channel0, &accomp.channel0);

    println!(
        "real separate_audio: input_dur={input_duration_secs:.3}s, vocals_dur={:.3}s (rms={:.1}), accompaniment_dur={:.3}s (rms={:.1}), ch0_corr={corr:.4}",
        vocals.duration_secs, vocals.rms_i16, accomp.duration_secs, accomp.rms_i16
    );

    for (label, stats) in [("vocals", &vocals), ("accompaniment", &accomp)] {
        assert_eq!(stats.sample_rate, 44_100, "{label} sample rate");
        assert_eq!(stats.channels, 2, "{label} channels");
        let dur_diff = (stats.duration_secs - input_duration_secs).abs();
        assert!(
            dur_diff <= 0.15,
            "{label} duration {:.3}s differs from input {:.3}s by {:.3}s (> 0.15s)",
            stats.duration_secs,
            input_duration_secs,
            dur_diff
        );
        assert!(
            stats.rms_i16 > 500.0,
            "{label} RMS {:.1} is not above 500",
            stats.rms_i16
        );
    }
    assert!(
        corr.is_finite() && corr.abs() < 0.5,
        "stem channel-0 correlation {corr:.4} is not below 0.5"
    );

    let state_out = daemon.handle_mcp_tool_call("inspect_project_state", &json!({}));
    let state_json = parse_tool_json(&state_out)?;
    ensure!(
        !state_out.is_error,
        "inspect_project_state failed: {state_json}"
    );
    let track_ids: Vec<&str> = state_json["tracks"]
        .as_array()
        .context("tracks missing in inspect_project_state")?
        .iter()
        .filter_map(|t| t["track_id"].as_str())
        .collect();
    assert!(
        track_ids.contains(&"mixture_vocals"),
        "mixture_vocals not registered in tracks: {track_ids:?}"
    );
    assert!(
        track_ids.contains(&"mixture_accompaniment"),
        "mixture_accompaniment not registered in tracks: {track_ids:?}"
    );

    Ok(())
}
