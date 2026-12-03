//! Look and sound consistency between what the daemon shows an agent or the UI and what an
//! export writes: both subtitle paths run through FFmpeg's libass, so the same timestamp must
//! give the same subtitle pixels.

use anyhow::{Context, Result, ensure};
use image::GrayImage;
use meditor_core::{
    export::{ExportSettings, ExportSnapshot, ffmpeg_on_path},
    project::{Caption, Project, SECOND},
};
use meditord::media::{FrameInspectParams, ImageFormat, TimeBasis, inspect_video_frames};
use std::{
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
