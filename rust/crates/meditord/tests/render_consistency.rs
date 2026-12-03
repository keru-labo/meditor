//! Look and sound consistency between what the daemon shows an agent or the UI and what an
//! export writes: subtitle paths run through FFmpeg's libass and exported audio loudness/true peak
//! must match `measure_audio_loudness` on the committed target within ±1 LU / ±1 dBTP.

use anyhow::{Context, Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use image::GrayImage;
use meditor_core::{
    export::{ExportSettings, ExportSnapshot, ffmpeg_on_path},
    project::{Caption, GraphNode, GraphNodeKind, Project, SECOND, Track},
    proposal::DataDisclosurePolicy,
};
use meditord::{
    LoadedDaemonSession,
    media::{
        FrameInspectParams, ImageFormat, LoudnessParams, TimeBasis, inspect_video_frames,
        measure_audio_loudness,
    },
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::{Command, Stdio},
};

const DURATION_US: i64 = 3 * SECOND;
const BACKGROUND_LUMA: i32 = 128;
/// A pixel belongs to the subtitle when it differs this much from the flat background. White
/// glyphs sit about +127 above it and the dark outline about -112 below it.
const SUBTITLE_DELTA: i32 = 40;
/// Mean absolute luma difference (0-255) allowed inside the subtitle region. The export is lossy
/// H.264, which smears glyph edges (measured about 12.7 here); a different font, size, or
/// position would differ by far more than this and also fail the IoU check.
const REGION_LUMA_TOLERANCE: f64 = 20.0;

fn ffmpeg(args: &[&str]) -> Result<()> {
    let output = Command::new(ffmpeg_on_path()?)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        .args(args)
        .stdin(Stdio::null())
        .output()?;
    ensure!(
        output.status.success(),
        "ffmpeg failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

fn flat_gray_video(dir: &Path) -> Result<PathBuf> {
    let video = dir.join("flat.mp4");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "color=c=0x808080:size=640x360:rate=30:duration=3",
        "-c:v",
        "libx264",
        "-pix_fmt",
        "yuv420p",
        video.to_str().unwrap(),
    ])?;
    Ok(video)
}

fn captioned_project(dir: &Path) -> Result<Project> {
    let mut project = Project::new(flat_gray_video(dir)?, vec![])?;
    project.captions.push(Caption {
        id: "sub_1".into(),
        start_us: SECOND / 2,
        end_us: 5 * SECOND / 2,
        speaker: String::new(),
        text: "Look and sound 字幕".into(),
    });
    Ok(project)
}

fn preview_frame(project: &Project, at_us: i64) -> Result<GrayImage> {
    // Matches the exact parameters meditor-ui sends in DaemonClient::inspect_video_frame.
    let output = inspect_video_frames(
        project,
        DURATION_US,
        &FrameInspectParams {
            time_basis: TimeBasis::Timeline,
            timestamps_us: &[at_us],
            width: 640,
            format: ImageFormat::Jpeg,
            quality: 78,
            render_subtitles: true,
            apply_canvas: true,
            show_guides: false,
            contact_sheet: false,
        },
    )?;
    Ok(image::load_from_memory(&output.image_bytes)?.to_luma8())
}

fn perception_frame(project: &Project, at_us: i64) -> Result<GrayImage> {
    let output = inspect_video_frames(
        project,
        DURATION_US,
        &FrameInspectParams {
            time_basis: TimeBasis::Timeline,
            timestamps_us: &[at_us],
            width: 640,
            format: ImageFormat::Png,
            quality: 100,
            render_subtitles: true,
            apply_canvas: true,
            show_guides: false,
            contact_sheet: false,
        },
    )?;
    Ok(image::load_from_memory(&output.image_bytes)?.to_luma8())
}

fn exported_frame(export: &Path, at_us: i64, dir: &Path) -> Result<GrayImage> {
    let png = dir.join(format!("export_{at_us}.png"));
    ffmpeg(&[
        "-ss",
        &format!("{:.3}", at_us as f64 / SECOND as f64),
        "-i",
        export.to_str().unwrap(),
        "-frames:v",
        "1",
        png.to_str().unwrap(),
    ])?;
    Ok(image::open(&png)
        .context("decode exported frame")?
        .to_luma8())
}

fn subtitle_mask(frame: &GrayImage) -> Vec<bool> {
    frame
        .pixels()
        .map(|p| (i32::from(p.0[0]) - BACKGROUND_LUMA).abs() > SUBTITLE_DELTA)
        .collect()
}

fn export_to_mp4(project: &Project, dir: &Path) -> Result<PathBuf> {
    ExportSnapshot::capture(project, DURATION_US, 0, 0, ExportSettings::default())
        .write(dir.join("export.mp4"))
}

fn assert_subtitle_regions_agree(
    label_a: &str,
    frame_a: &GrayImage,
    label_b: &str,
    frame_b: &GrayImage,
) {
    assert_eq!(
        frame_a.dimensions(),
        frame_b.dimensions(),
        "{label_a} and {label_b} dimensions differ"
    );

    let mask_a = subtitle_mask(frame_a);
    let mask_b = subtitle_mask(frame_b);
    let pixels_a = mask_a.iter().filter(|m| **m).count();
    assert!(
        pixels_a > 500,
        "{label_a} frame must show the subtitle, found {pixels_a} subtitle pixels"
    );

    let overlap = mask_a
        .iter()
        .zip(&mask_b)
        .filter(|(a, b)| **a && **b)
        .count();
    let union = mask_a
        .iter()
        .zip(&mask_b)
        .filter(|(a, b)| **a || **b)
        .count();
    let iou = overlap as f64 / union as f64;
    assert!(
        iou >= 0.85,
        "{label_a} vs {label_b} subtitle regions disagree: IoU {iou:.3} ({pixels_a} px)"
    );

    let region_diff: f64 = frame_a
        .pixels()
        .zip(frame_b.pixels())
        .zip(mask_a.iter().zip(&mask_b))
        .filter(|(_, (a, b))| **a || **b)
        .map(|((p, e), _)| f64::from(p.0[0].abs_diff(e.0[0])))
        .sum::<f64>()
        / union as f64;
    assert!(
        region_diff <= REGION_LUMA_TOLERANCE,
        "{label_a} vs {label_b} mean luma difference inside the subtitle region is \
         {region_diff:.2} (limit {REGION_LUMA_TOLERANCE})"
    );
}

#[test]
fn preview_perception_and_export_frames_draw_the_same_subtitle_pixels() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let project = captioned_project(dir.path())?;
    let export = export_to_mp4(&project, dir.path())?;

    // 1.5 s is inside the caption. 0.1 s is before it and must stay clean in all three paths.
    let preview = preview_frame(&project, 3 * SECOND / 2)?;
    let perception = perception_frame(&project, 3 * SECOND / 2)?;
    let exported = exported_frame(&export, 3 * SECOND / 2, dir.path())?;

    assert_subtitle_regions_agree("perception", &perception, "export", &exported);
    assert_subtitle_regions_agree("preview", &preview, "export", &exported);
    assert_subtitle_regions_agree("preview", &preview, "perception", &perception);

    let before_preview = subtitle_mask(&preview_frame(&project, SECOND / 10)?);
    let before_perception = subtitle_mask(&perception_frame(&project, SECOND / 10)?);
    let before_export = subtitle_mask(&exported_frame(&export, SECOND / 10, dir.path())?);
    assert!(before_preview.iter().filter(|m| **m).count() < 20);
    assert!(before_perception.iter().filter(|m| **m).count() < 20);
    assert!(before_export.iter().filter(|m| **m).count() < 20);
    Ok(())
}

fn write_tone_wav(path: &Path, duration_secs: u32, freq_hz: f32, amplitude: f32) -> Result<()> {
    let spec = hound::WavSpec {
        channels: 2,
        sample_rate: 48_000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)?;
    let frames = duration_secs as usize * 48_000;
    for i in 0..frames {
        let t = i as f32 / 48_000.0;
        let sample =
            (amplitude * (2.0 * std::f32::consts::PI * freq_hz * t).sin() * i16::MAX as f32) as i16;
        writer.write_sample(sample)?;
        writer.write_sample(sample)?;
    }
    writer.finalize()?;
    Ok(())
}

fn call_mcp_tool(daemon: &mut LoadedDaemonSession, name: &str, args: Value) -> Result<Vec<Value>> {
    let out = daemon.handle_mcp_tool_call(name, &args);
    ensure!(!out.is_error, "{name} failed: {:?}", out.content);
    Ok(out.content)
}

fn assert_look_and_sound_agree(
    dir: &Path,
    name: &str,
    mut project: Project,
    at_us: i64,
) -> Result<()> {
    let project_path = dir.join(format!("{name}.meditor.json"));
    project.save(&project_path)?;
    let mut daemon =
        LoadedDaemonSession::open(&project_path, None, DataDisclosurePolicy::default())?;

    // 1. Capture daemon perception frame via MCP `inspect_video_frame` on committed target.
    let frame_blocks = call_mcp_tool(
        &mut daemon,
        "inspect_video_frame",
        json!({
            "target": { "kind": "committed" },
            "time_basis": "timeline",
            "timestamps_us": [at_us],
            "width": 640,
            "format": "png",
            "quality": 100,
            "render_subtitles": true,
            "apply_canvas": true,
            "layout": "single"
        }),
    )?;
    let image_b64 = frame_blocks
        .iter()
        .find(|b| b.get("type").and_then(Value::as_str) == Some("image"))
        .and_then(|b| b.get("data").and_then(Value::as_str))
        .context("inspect_video_frame image block missing")?;
    let perception = image::load_from_memory(&BASE64.decode(image_b64)?)?.to_luma8();

    // 2. Measure committed mix loudness via MCP `measure_audio_loudness`.
    let loud_blocks = call_mcp_tool(
        &mut daemon,
        "measure_audio_loudness",
        json!({
            "target": { "kind": "committed" },
            "time_basis": "timeline",
            "range_us": [0, DURATION_US],
            "scope": "mix"
        }),
    )?;
    let loud_text = loud_blocks
        .iter()
        .rev()
        .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
        .and_then(|b| b.get("text").and_then(Value::as_str))
        .context("measure_audio_loudness text payload missing")?;
    let loud_json: Value = serde_json::from_str(loud_text)?;
    let committed_lufs = loud_json["measurements"]["mix"]["integrated_lufs"]
        .as_f64()
        .context("committed integrated_lufs missing")?;
    let committed_tp = loud_json["measurements"]["mix"]["true_peak_dbtp"]
        .as_f64()
        .context("committed true_peak_dbtp missing")?;

    // 3. Export committed project to MP4 via ExportSnapshot.
    let export_mp4 = ExportSnapshot::capture(
        daemon.session.project(),
        DURATION_US,
        0,
        0,
        ExportSettings::default(),
    )
    .write(dir.join(format!("{name}_export.mp4")))?;

    // 4a. Look consistency: subtitle pixels in exported MP4 match daemon perception frame.
    let exported_img = exported_frame(&export_mp4, at_us, dir)?;
    assert_subtitle_regions_agree(
        &format!("{name}:perception"),
        &perception,
        &format!("{name}:export"),
        &exported_img,
    );

    // 4b. Sound consistency: exported MP4 audio loudness and true peak agree within ±1 LU / ±1 dB.
    let exported_project = Project::new(export_mp4, vec![])?;
    let exported_loud = measure_audio_loudness(
        &exported_project,
        DURATION_US,
        &LoudnessParams {
            time_basis: TimeBasis::Timeline,
            range_us: Some([0, DURATION_US]),
            scope: "mix",
            include_short_term_series: false,
            series_step_ms: 1000,
            clipping_threshold_dbtp: -0.3,
        },
    )?;

    let lufs_diff = (exported_loud.integrated_lufs - committed_lufs).abs();
    let tp_diff = (exported_loud.true_peak_dbtp - committed_tp).abs();
    eprintln!(
        "[consistency {name}] committed=({committed_lufs:.2} LUFS, {committed_tp:.2} dBTP) \
         exported=({:.2} LUFS, {:.2} dBTP) diff=({lufs_diff:.2} LU, {tp_diff:.2} dB)",
        exported_loud.integrated_lufs, exported_loud.true_peak_dbtp
    );
    assert!(
        committed_lufs > -40.0 && exported_loud.integrated_lufs > -40.0,
        "expected audible test signal, got committed={committed_lufs}, exported={}",
        exported_loud.integrated_lufs
    );
    assert!(
        lufs_diff <= 1.0,
        "{name}: exported LUFS {:.2} disagrees with committed {:.2} by {lufs_diff:.2} LU (> 1.0)",
        exported_loud.integrated_lufs,
        committed_lufs
    );
    assert!(
        tp_diff <= 1.0,
        "{name}: exported true peak {:.2} dBTP disagrees with committed {:.2} dBTP by {tp_diff:.2} dB (> 1.0)",
        exported_loud.true_peak_dbtp,
        committed_tp
    );
    Ok(())
}

#[test]
fn look_and_sound_consistency_gate_standard_and_v3_graph_exports() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let video = flat_gray_video(dir.path())?;
    let game_wav = dir.path().join("game.wav");
    let voice_wav = dir.path().join("voice.wav");
    write_tone_wav(&game_wav, 3, 220.0, 0.20)?;
    write_tone_wav(&voice_wav, 3, 440.0, 0.30)?;

    let base_tracks = vec![
        Track {
            name: "game".into(),
            path: game_wav,
            offset_us: 0,
            gain: 0.65,
        },
        Track {
            name: "voice".into(),
            path: voice_wav,
            offset_us: 100_000,
            gain: 0.90,
        },
    ];
    let caption = Caption {
        id: "sub_1".into(),
        start_us: SECOND / 2,
        end_us: 5 * SECOND / 2,
        speaker: "話者A".into(),
        text: "Look and sound 字幕".into(),
    };

    // Case 1: Standard multi-track PCM-pipe export path.
    let mut standard_project = Project::new(video.clone(), base_tracks.clone())?;
    standard_project.captions.push(caption.clone());
    assert_look_and_sound_agree(dir.path(), "standard", standard_project, 3 * SECOND / 2)?;

    // Case 2: v3 filter_complex export path (with an alimiter node on mix).
    let mut v3_project = Project::new(video, base_tracks)?;
    v3_project.captions.push(caption);
    let mut limiter_params = BTreeMap::new();
    limiter_params.insert("limit".into(), json!(-1.5));
    limiter_params.insert("level".into(), json!(false));
    v3_project.processing_graph.nodes.push(GraphNode {
        id: "mix_limiter".into(),
        kind: GraphNodeKind::Audio,
        filter: "alimiter".into(),
        target_track_id: Some("mix".into()),
        params: limiter_params,
    });
    assert_look_and_sound_agree(dir.path(), "v3_graph", v3_project, 3 * SECOND / 2)?;
    Ok(())
}
