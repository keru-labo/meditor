//! Long-form performance gate on a 10,000-subtitle, 3-audio-track fixture project.
//!
//! `docs/requirements.md` requires responsive subtitle selection and editing at 10,000 captions
//! without stating a hard millisecond figure, so this test uses generous regression-catching
//! bounds (500 ms per warm read / cached measurement, 15 s cold FFmpeg measurement) that detect
//! quadratic or full-scan regressions without flaking on loaded CI runners.

use anyhow::{Result, ensure};
use meditor_core::{
    export::ffmpeg_on_path,
    history::Edit,
    human_review::HumanReviewController,
    project::{Caption, Project, SECOND, Track},
    proposal::DataDisclosurePolicy,
};
use meditord::LoadedDaemonSession;
use serde_json::{Value, json};
use std::{
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

const SUBTITLE_COUNT: usize = 10_000;
const FIXTURE_DURATION_SECS: u32 = 10;
const WARM_BOUND: Duration = Duration::from_millis(500);
const COLD_AUDIO_BOUND: Duration = Duration::from_secs(15);

fn write_sine_wav(
    path: &Path,
    duration_secs: u32,
    freq_hz: f32,
    amplitude: f32,
    burst_start_s: f32,
    burst_end_s: f32,
) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)?;
    let total_frames = duration_secs as usize * 48_000;
    for i in 0..total_frames {
        let t = i as f32 / 48_000.0;
        let sample = if t >= burst_start_s && t < burst_end_s {
            (amplitude * (2.0 * std::f32::consts::PI * freq_hz * t).sin() * i16::MAX as f32) as i16
        } else {
            0
        };
        writer.write_sample(sample)?;
        writer.write_sample(sample)?;
    }
    writer.finalize()?;
    Ok(())
}

fn write_fixture_video(path: &Path, duration_secs: u32) -> Result<()> {
    let output = Command::new(ffmpeg_on_path()?)
        .args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-nostdin",
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("color=c=0x404040:size=320x180:rate=10:duration={duration_secs}"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-pix_fmt",
            "yuv420p",
        ])
        .arg(path)
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        output.status.success(),
        "ffmpeg video fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn build_10k_fixture(dir: &Path) -> Result<PathBuf> {
    let video = dir.join("long_form.mp4");
    write_fixture_video(&video, FIXTURE_DURATION_SECS)?;

    let game_wav = dir.join("game.wav");
    let speaker_a_wav = dir.join("speaker_a.wav");
    let speaker_b_wav = dir.join("speaker_b.wav");
    write_sine_wav(&game_wav, FIXTURE_DURATION_SECS, 220.0, 0.12, 0.0, 10.0)?;
    write_sine_wav(&speaker_a_wav, FIXTURE_DURATION_SECS, 440.0, 0.35, 1.0, 4.0)?;
    write_sine_wav(&speaker_b_wav, FIXTURE_DURATION_SECS, 660.0, 0.25, 5.0, 8.0)?;

    let tracks = vec![
        Track {
            name: "game".into(),
            path: game_wav,
            offset_us: 0,
            gain: 1.0,
        },
        Track {
            name: "speaker_a".into(),
            path: speaker_a_wav,
            offset_us: 0,
            gain: 1.0,
        },
        Track {
            name: "speaker_b".into(),
            path: speaker_b_wav,
            offset_us: 0,
            gain: 1.0,
        },
    ];

    let mut project = Project::new(video, tracks)?;
    project.captions.reserve(SUBTITLE_COUNT);
    for i in 0..SUBTITLE_COUNT {
        let start_us = i as i64 * 1_000;
        let end_us = if i == 0 {
            // One full-timeline caption to verify the interval tree handles long spans.
            FIXTURE_DURATION_SECS as i64 * SECOND
        } else {
            start_us + 800
        };
        project.captions.push(Caption {
            id: format!("sub_{i:05}"),
            start_us,
            end_us,
            speaker: if i % 2 == 0 { "話者A" } else { "話者B" }.into(),
            text: format!("長尺字幕 #{i}"),
        });
    }

    let project_path = dir.join("long_form.meditor.json");
    project.save(&project_path)?;
    Ok(project_path)
}

fn call_ok_json(daemon: &mut LoadedDaemonSession, name: &str, args: Value) -> Result<Value> {
    let out = daemon.handle_mcp_tool_call(name, &args);
    ensure!(!out.is_error, "{name} failed: {:?}", out.content);
    let text = out
        .content
        .iter()
        .rev()
        .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .and_then(|b| b.get("text").and_then(Value::as_str))
        .expect("tool text payload");
    Ok(serde_json::from_str(text)?)
}

fn median(samples: &mut [Duration]) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

#[test]
fn ten_thousand_subtitles_and_multi_track_audio_stay_responsive_and_use_session_cache() -> Result<()>
{
    let dir = tempfile::tempdir()?;
    let project_path = build_10k_fixture(dir.path())?;
    let mut daemon =
        LoadedDaemonSession::open(&project_path, None, DataDisclosurePolicy::default())?;

    // 1. inspect_project_state (5 runs)
    let mut state_times = Vec::with_capacity(5);
    for _ in 0..5 {
        let start = Instant::now();
        let payload = call_ok_json(&mut daemon, "inspect_project_state", json!({}))?;
        state_times.push(start.elapsed());
        assert_eq!(payload["subtitle_count"], SUBTITLE_COUNT);
        assert_eq!(payload["tracks"].as_array().unwrap().len(), 3);
    }
    let state_median = median(&mut state_times);
    eprintln!(
        "[perf 10k] inspect_project_state: median={:.2}ms range=[{:.2}..{:.2}]ms",
        state_median.as_secs_f64() * 1000.0,
        state_times.first().unwrap().as_secs_f64() * 1000.0,
        state_times.last().unwrap().as_secs_f64() * 1000.0,
    );
    assert!(
        state_median < WARM_BOUND,
        "inspect_project_state median {state_median:?} exceeded {WARM_BOUND:?}"
    );

    // 2. read_timeline_window: full-range paged + tail window (1 index warmup + 5 timed runs)
    let full_first = call_ok_json(
        &mut daemon,
        "read_timeline_window",
        json!({ "limit": 50, "include": ["subtitles"] }),
    )?;
    assert_eq!(full_first["subtitles"].as_array().unwrap().len(), 50);
    assert_eq!(full_first["next_cursor"], "50");

    let mut full_page_times = Vec::with_capacity(5);
    let mut tail_window_times = Vec::with_capacity(5);
    for _ in 0..5 {
        let t0 = Instant::now();
        let page2 = call_ok_json(
            &mut daemon,
            "read_timeline_window",
            json!({ "limit": 50, "cursor": "50", "include": ["subtitles"] }),
        )?;
        full_page_times.push(t0.elapsed());
        let subs = page2["subtitles"].as_array().unwrap();
        assert_eq!(subs.len(), 50);
        assert_eq!(subs[0]["id"], "sub_00050");
        assert_eq!(page2["next_cursor"], "100");

        let t1 = Instant::now();
        let tail = call_ok_json(
            &mut daemon,
            "read_timeline_window",
            json!({
                "range_us": [9_950_000, 9_980_000],
                "limit": 100,
                "include": ["subtitles"]
            }),
        )?;
        tail_window_times.push(t1.elapsed());
        let tail_subs = tail["subtitles"].as_array().unwrap();
        // sub_00000 spans the full timeline + sub_09950..sub_09979 (30 captions) = 31 total.
        assert_eq!(tail_subs.len(), 31);
        assert_eq!(tail_subs[0]["id"], "sub_00000");
        assert_eq!(tail_subs[1]["id"], "sub_09950");
        assert_eq!(tail_subs[30]["id"], "sub_09979");
        assert!(tail["next_cursor"].is_null());
    }
    let full_page_median = median(&mut full_page_times);
    let tail_window_median = median(&mut tail_window_times);
    eprintln!(
        "[perf 10k] read_timeline_window(full page 50): median={:.2}ms range=[{:.2}..{:.2}]ms",
        full_page_median.as_secs_f64() * 1000.0,
        full_page_times.first().unwrap().as_secs_f64() * 1000.0,
        full_page_times.last().unwrap().as_secs_f64() * 1000.0,
    );
    eprintln!(
        "[perf 10k] read_timeline_window(tail 30ms window): median={:.2}ms range=[{:.2}..{:.2}]ms",
        tail_window_median.as_secs_f64() * 1000.0,
        tail_window_times.first().unwrap().as_secs_f64() * 1000.0,
        tail_window_times.last().unwrap().as_secs_f64() * 1000.0,
    );
    assert!(
        full_page_median < WARM_BOUND,
        "read_timeline_window paged median {full_page_median:?} exceeded {WARM_BOUND:?}"
    );
    assert!(
        tail_window_median < WARM_BOUND,
        "read_timeline_window tail median {tail_window_median:?} exceeded {WARM_BOUND:?}"
    );

    // 3. read_transcription indexed source window (5 runs)
    let mut tx_times = Vec::with_capacity(5);
    for _ in 0..5 {
        let t0 = Instant::now();
        let tx = call_ok_json(
            &mut daemon,
            "read_transcription",
            json!({ "source_range_us": [9_500_000, 9_520_000], "limit": 50 }),
        )?;
        tx_times.push(t0.elapsed());
        let utts = tx["utterances"].as_array().unwrap();
        assert_eq!(utts.len(), 21);
        assert_eq!(utts[0]["utterance_id"], "sub_00000");
        assert_eq!(utts[1]["utterance_id"], "sub_09500");
    }
    let tx_median = median(&mut tx_times);
    eprintln!(
        "[perf 10k] read_transcription(tail 20ms): median={:.2}ms range=[{:.2}..{:.2}]ms",
        tx_median.as_secs_f64() * 1000.0,
        tx_times.first().unwrap().as_secs_f64() * 1000.0,
        tx_times.last().unwrap().as_secs_f64() * 1000.0,
    );
    assert!(
        tx_median < WARM_BOUND,
        "read_transcription median {tx_median:?} exceeded {WARM_BOUND:?}"
    );

    // 4. measure_audio_loudness across mix + all 3 tracks (cold vs cached in .meditor-session/)
    let loudness_args = json!({
        "time_basis": "timeline",
        "range_us": [1_000_000, 5_000_000],
        "scope": ["mix", "game", "speaker_a", "speaker_b"]
    });
    let cold_loud_start = Instant::now();
    let cold_loud = call_ok_json(&mut daemon, "measure_audio_loudness", loudness_args.clone())?;
    let cold_loud_elapsed = cold_loud_start.elapsed();
    assert!(
        cold_loud_elapsed < COLD_AUDIO_BOUND,
        "cold measure_audio_loudness took {cold_loud_elapsed:?}"
    );
    let cache_dir = dir.path().join(".meditor-session").join("cache");
    let cache_entries_after_loud: Vec<_> = fs::read_dir(&cache_dir)?
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with("loudness_"))
        .collect();
    assert_eq!(
        cache_entries_after_loud.len(),
        4,
        "expected 4 cached loudness entries (mix + 3 tracks) in {}",
        cache_dir.display()
    );

    let mut warm_loud_times = Vec::with_capacity(5);
    for _ in 0..5 {
        let t0 = Instant::now();
        let warm_loud = call_ok_json(&mut daemon, "measure_audio_loudness", loudness_args.clone())?;
        warm_loud_times.push(t0.elapsed());
        assert_eq!(warm_loud["measurements"], cold_loud["measurements"]);
    }
    let warm_loud_median = median(&mut warm_loud_times);
    eprintln!(
        "[perf 10k] measure_audio_loudness(4 scopes): cold={:.2}ms warm_median={:.2}ms range=[{:.2}..{:.2}]ms",
        cold_loud_elapsed.as_secs_f64() * 1000.0,
        warm_loud_median.as_secs_f64() * 1000.0,
        warm_loud_times.first().unwrap().as_secs_f64() * 1000.0,
        warm_loud_times.last().unwrap().as_secs_f64() * 1000.0,
    );
    assert!(
        warm_loud_median < WARM_BOUND,
        "warm measure_audio_loudness median {warm_loud_median:?} exceeded {WARM_BOUND:?}"
    );

    // 5. analyze_waveform_and_speech with 20 subtitle comparisons spanning the 10k range
    let compare_ids: Vec<String> = (0..20).map(|i| format!("sub_{:05}", i * 500)).collect();
    let wave_args = json!({
        "time_basis": "timeline",
        "range_us": [500_000, 4_500_000],
        "track_id": "speaker_a",
        "bin_ms": 25,
        "compare_subtitle_ids": compare_ids
    });
    let cold_wave_start = Instant::now();
    let cold_wave = call_ok_json(
        &mut daemon,
        "analyze_waveform_and_speech",
        wave_args.clone(),
    )?;
    let cold_wave_elapsed = cold_wave_start.elapsed();
    assert!(
        cold_wave_elapsed < COLD_AUDIO_BOUND,
        "cold analyze_waveform_and_speech took {cold_wave_elapsed:?}"
    );
    assert_eq!(
        cold_wave["subtitle_alignment"].as_array().unwrap().len(),
        20
    );
    assert!(
        !cold_wave["speech_segments"].as_array().unwrap().is_empty(),
        "expected detected speech burst on speaker_a"
    );

    let mut warm_wave_times = Vec::with_capacity(5);
    for _ in 0..5 {
        let t0 = Instant::now();
        let warm_wave = call_ok_json(
            &mut daemon,
            "analyze_waveform_and_speech",
            wave_args.clone(),
        )?;
        warm_wave_times.push(t0.elapsed());
        assert_eq!(warm_wave["bins"], cold_wave["bins"]);
        assert_eq!(warm_wave["speech_segments"], cold_wave["speech_segments"]);
        assert_eq!(
            warm_wave["subtitle_alignment"].as_array().unwrap().len(),
            20
        );
    }
    let warm_wave_median = median(&mut warm_wave_times);
    eprintln!(
        "[perf 10k] analyze_waveform_and_speech(speaker_a + 20 subs): cold={:.2}ms warm_median={:.2}ms range=[{:.2}..{:.2}]ms",
        cold_wave_elapsed.as_secs_f64() * 1000.0,
        warm_wave_median.as_secs_f64() * 1000.0,
        warm_wave_times.first().unwrap().as_secs_f64() * 1000.0,
        warm_wave_times.last().unwrap().as_secs_f64() * 1000.0,
    );
    assert!(
        warm_wave_median < WARM_BOUND,
        "warm analyze_waveform_and_speech median {warm_wave_median:?} exceeded {WARM_BOUND:?}"
    );

    // 6. Prove cache invalidation: lowering speaker_a gain by ~6 dB changes measured LUFS.
    let before_lufs = cold_loud["measurements"]["speaker_a"]["integrated_lufs"]
        .as_f64()
        .unwrap();
    {
        let mut human = HumanReviewController::new(&mut daemon.session);
        human.apply_direct_edit(Edit::AudioTrackGain {
            track_index: 1,
            track_name: "speaker_a".into(),
            gain: 0.5,
        })?;
    }
    let after_loud = call_ok_json(
        &mut daemon,
        "measure_audio_loudness",
        json!({
            "time_basis": "timeline",
            "range_us": [1_000_000, 5_000_000],
            "scope": ["speaker_a"]
        }),
    )?;
    let after_lufs = after_loud["measurements"]["speaker_a"]["integrated_lufs"]
        .as_f64()
        .unwrap();
    assert!(
        (after_lufs - before_lufs) < -4.5,
        "cache served stale loudness after gain edit: before={before_lufs}, after={after_lufs}"
    );

    Ok(())
}
