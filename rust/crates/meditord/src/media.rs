//! FFmpeg/ffprobe video frame, BS.1770-4 / EBU R128 loudness, and waveform measurement.

use crate::cache::{CachedWaveformAudio, SessionRuntime, loudness_cache_key, waveform_cache_key};
use anyhow::{Context, Result, bail, ensure};
use meditor_core::{
    caption_overlay::CaptionIntervalIndex,
    export::{atempo_chain, caption_script_for_project, ffmpeg_on_path},
    project::{CanvasAspect, Caption, ClipRange, GraphNodeKind, Project, SECOND, Track, VideoClip},
};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::OnceLock,
};

pub const LOUDNESS_STANDARD: &str = "ITU-R BS.1770-4 / EBU R128 (FFmpeg loudnorm)";

fn default_loudness_standard() -> &'static str {
    LOUDNESS_STANDARD
}
const MAX_WAVEFORM_BINS: usize = 200;
const MAX_CLIPPING_SPANS: usize = 50;
const MAX_SERIES_POINTS: usize = 200;
const FLOOR_DB: f64 = -96.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeBasis {
    Timeline,
    Source,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VideoProbeInfo {
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration_us: i64,
    pub is_vfr: bool,
    #[serde(default)]
    pub has_edit_list: bool,
    pub has_audio_stream: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageFormat {
    Jpeg,
    Webp,
    Png,
}

impl ImageFormat {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "jpeg" | "jpg" => Ok(Self::Jpeg),
            "webp" => Ok(Self::Webp),
            "png" => Ok(Self::Png),
            other => bail!("未対応の画像形式です: {other} (jpeg / webp / png のみ対応)"),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Jpeg => "jpeg",
            Self::Webp => "webp",
            Self::Png => "png",
        }
    }

    pub fn mime_type(self) -> &'static str {
        match self {
            Self::Jpeg => "image/jpeg",
            Self::Webp => "image/webp",
            Self::Png => "image/png",
        }
    }

    pub fn extension(self) -> &'static str {
        match self {
            Self::Jpeg => "jpg",
            Self::Webp => "webp",
            Self::Png => "png",
        }
    }
}

#[derive(Clone, Debug, Serialize)]
pub struct ActiveSubtitleObservation {
    pub id: String,
    pub speaker: String,
    pub text: String,
    pub bbox_norm: BboxNorm,
    pub line_count: usize,
    pub overflow_warning: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct BboxNorm {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

#[derive(Clone, Debug, Serialize)]
pub struct VisualStats {
    pub mean_luma: f64,
    pub is_black_frame: bool,
}

#[derive(Clone, Debug, Serialize)]
pub struct FrameObservation {
    pub requested_us: i64,
    pub actual_pts_us: i64,
    pub clip_id: String,
    pub source_pts_us: i64,
    pub active_subtitles: Vec<ActiveSubtitleObservation>,
    pub visual_stats: VisualStats,
}

#[derive(Clone, Debug)]
pub struct FrameInspectionOutput {
    pub image_bytes: Vec<u8>,
    pub mime_type: &'static str,
    pub format: &'static str,
    pub layout: &'static str,
    pub width: u32,
    pub height: u32,
    pub frames: Vec<FrameObservation>,
}

#[derive(Clone, Debug, Serialize)]
pub struct FrameComparisonEntry {
    pub requested_us: i64,
    pub source_pts_us: i64,
    pub mean_abs_diff: f64,
    pub subtitles_changed: bool,
    pub before_subtitles: Vec<ActiveSubtitleObservation>,
    pub after_subtitles: Vec<ActiveSubtitleObservation>,
}

#[derive(Clone, Debug)]
pub struct FrameComparisonOutput {
    pub image_bytes: Vec<u8>,
    pub mime_type: &'static str,
    pub format: &'static str,
    pub width: u32,
    pub height: u32,
    pub comparisons: Vec<FrameComparisonEntry>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ClippingSpan {
    pub start_us: i64,
    pub end_us: i64,
    pub max_dbtp: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ShortTermPoint {
    pub offset_us: i64,
    pub short_term_lufs: f64,
    pub momentary_lufs: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LoudnessMetrics {
    #[serde(skip_deserializing, default = "default_loudness_standard")]
    pub standard: &'static str,
    pub integrated_lufs: f64,
    pub short_term_max_lufs: f64,
    pub short_term_min_lufs: f64,
    pub momentary_max_lufs: f64,
    pub loudness_range_lu: f64,
    pub true_peak_dbtp: f64,
    pub sample_peak_dbfs: f64,
    pub noise_floor_dbfs: f64,
    pub clipping_spans: Vec<ClippingSpan>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub short_term_series: Option<Vec<ShortTermPoint>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WaveformBin {
    pub offset_us: i64,
    pub rms_dbfs: f64,
    pub peak_dbfs: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SpeechSegment {
    pub start_us: i64,
    pub end_us: i64,
    pub onset_us: i64,
    pub peak_dbfs: f64,
    pub confidence: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SilenceSegment {
    pub start_us: i64,
    pub end_us: i64,
}

#[derive(Clone, Debug, Serialize)]
pub struct SubtitleAlignment {
    pub subtitle_id: String,
    pub subtitle_start_us: i64,
    pub subtitle_end_us: i64,
    pub nearest_speech_onset_us: Option<i64>,
    pub nearest_speech_end_us: Option<i64>,
    pub onset_delta_us: Option<i64>,
    pub offset_delta_us: Option<i64>,
    pub note: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct WaveformAnalysis {
    pub track_id: String,
    pub time_basis: TimeBasis,
    pub range_us: [i64; 2],
    pub bin_ms: i64,
    pub bins: Vec<WaveformBin>,
    pub speech_segments: Vec<SpeechSegment>,
    pub silence_segments: Vec<SilenceSegment>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub subtitle_alignment: Vec<SubtitleAlignment>,
}

pub fn ffprobe_on_path() -> Result<PathBuf> {
    let program = format!("ffprobe{}", std::env::consts::EXE_SUFFIX);
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(&program))
                .find(|entry| entry.is_file())
        })
        .context("計測には PATH 上の ffprobe が必要です")
}

pub fn probe_video_info(video_path: &Path) -> Result<VideoProbeInfo> {
    ensure!(
        video_path.is_file(),
        "元動画が見つかりません ({})",
        video_path.display()
    );
    let output = Command::new(ffprobe_on_path()?)
        .args([
            "-v",
            "error",
            "-print_format",
            "json",
            "-show_format",
            "-show_streams",
        ])
        .arg(video_path)
        .stdin(Stdio::null())
        .output()
        .context("ffprobe の起動に失敗しました")?;
    ensure!(
        output.status.success(),
        "ffprobe が失敗しました: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    let parsed: Value =
        serde_json::from_slice(&output.stdout).context("ffprobe JSON を解析できません")?;
    let streams = parsed
        .get("streams")
        .and_then(Value::as_array)
        .context("ffprobe 出力に streams がありません")?;
    let video_stream = streams
        .iter()
        .find(|stream| stream.get("codec_type").and_then(Value::as_str) == Some("video"))
        .context("映像ストリームが見つかりません")?;
    let width = video_stream
        .get("width")
        .and_then(Value::as_u64)
        .context("映像幅を取得できません")? as u32;
    let height = video_stream
        .get("height")
        .and_then(Value::as_u64)
        .context("映像高さを取得できません")? as u32;

    let avg_fps = video_stream
        .get("avg_frame_rate")
        .and_then(Value::as_str)
        .and_then(parse_fraction);
    let real_fps = video_stream
        .get("r_frame_rate")
        .and_then(Value::as_str)
        .and_then(parse_fraction);
    let fps = avg_fps.or(real_fps).unwrap_or(30.0);
    let is_vfr = match (avg_fps, real_fps) {
        (Some(a), Some(r)) if a > 0.0 && r > 0.0 => (a - r).abs() / r > 0.02,
        _ => false,
    };

    let duration_sec = video_stream
        .get("duration")
        .and_then(Value::as_str)
        .and_then(|value| value.parse::<f64>().ok())
        .or_else(|| {
            parsed
                .get("format")
                .and_then(|format| format.get("duration"))
                .and_then(Value::as_str)
                .and_then(|value| value.parse::<f64>().ok())
        })
        .context("動画の長さを取得できません")?;
    let duration_us = (duration_sec * SECOND as f64).round() as i64;
    ensure!(duration_us > 0, "動画の長さが 0 以下です");

    let has_audio_stream = streams
        .iter()
        .any(|stream| stream.get("codec_type").and_then(Value::as_str) == Some("audio"));
    let has_edit_list = detect_mp4_edit_list(video_path);

    Ok(VideoProbeInfo {
        width,
        height,
        fps,
        duration_us,
        is_vfr,
        has_edit_list,
        has_audio_stream,
    })
}

/// Scans ISO-BMFF / MP4 container boxes (`moov -> trak -> edts -> elst`) for an edit list atom.
fn detect_mp4_edit_list(path: &Path) -> bool {
    let Ok(bytes) = fs::read(path) else {
        return false;
    };
    scan_mp4_boxes_for_elst(&bytes, 0)
}

fn scan_mp4_boxes_for_elst(data: &[u8], depth: usize) -> bool {
    if depth > 6 {
        return false;
    }
    let mut offset = 0usize;
    while offset + 8 <= data.len() {
        let raw_size = u32::from_be_bytes([
            data[offset],
            data[offset + 1],
            data[offset + 2],
            data[offset + 3],
        ]) as usize;
        let box_type = &data[offset + 4..offset + 8];
        let (header_len, box_size) = if raw_size == 1 {
            if offset + 16 > data.len() {
                break;
            }
            let ext = u64::from_be_bytes([
                data[offset + 8],
                data[offset + 9],
                data[offset + 10],
                data[offset + 11],
                data[offset + 12],
                data[offset + 13],
                data[offset + 14],
                data[offset + 15],
            ]) as usize;
            (16, ext)
        } else if raw_size == 0 {
            (8, data.len() - offset)
        } else {
            (8, raw_size)
        };
        if box_size < header_len || offset.saturating_add(box_size) > data.len() {
            break;
        }
        if box_type == b"elst" {
            return true;
        }
        if matches!(box_type, b"moov" | b"trak" | b"edts") {
            let payload = &data[offset + header_len..offset + box_size];
            if scan_mp4_boxes_for_elst(payload, depth + 1) {
                return true;
            }
        }
        offset += box_size;
    }
    false
}

/// Returns `(timeline_start_us, timeline_end_us, source_start_us, source_end_us)` for a caption.
pub fn caption_times(
    project: &Project,
    range: ClipRange,
    caption: &Caption,
) -> (i64, i64, i64, i64) {
    if project.captions_use_source_time {
        (
            caption.start_us - range.source_start_us,
            caption.end_us - range.source_start_us,
            caption.start_us,
            caption.end_us,
        )
    } else {
        (
            caption.start_us,
            caption.end_us,
            caption.start_us + range.source_start_us,
            caption.end_us + range.source_start_us,
        )
    }
}

pub fn resolve_point_detail(
    project: &Project,
    duration_us: i64,
    time_basis: TimeBasis,
    requested_us: i64,
) -> Result<(i64, i64, String, PathBuf)> {
    let tl_dur = project.timeline_duration_us(duration_us);
    match time_basis {
        TimeBasis::Timeline => {
            ensure!(
                requested_us >= 0 && requested_us < tl_dur,
                "タイムライン時刻 {requested_us} us が範囲 [0, {tl_dur}) 外です"
            );
            if let Some((clip_id, path, source_us)) =
                project.resolve_timeline_point(duration_us, requested_us)
            {
                return Ok((requested_us, source_us, clip_id, path));
            }
            let range = project.playback_range(duration_us);
            Ok((
                requested_us,
                requested_us + range.source_start_us,
                "clip_01".to_owned(),
                project.video.clone(),
            ))
        }
        TimeBasis::Source => {
            ensure!(
                requested_us >= 0 && requested_us < duration_us,
                "素材時刻 {requested_us} us が範囲 [0, {duration_us}) 外です"
            );
            let range = project.playback_range(duration_us);
            Ok((
                requested_us - range.source_start_us,
                requested_us,
                "clip_01".to_owned(),
                project.video.clone(),
            ))
        }
    }
}

pub fn resolve_point_us(
    project: &Project,
    duration_us: i64,
    time_basis: TimeBasis,
    requested_us: i64,
) -> Result<(i64, i64)> {
    let (tl, src, _, _) = resolve_point_detail(project, duration_us, time_basis, requested_us)?;
    Ok((tl, src))
}

pub fn resolve_range_us(
    project: &Project,
    duration_us: i64,
    time_basis: TimeBasis,
    range_us: Option<[i64; 2]>,
) -> Result<([i64; 2], [i64; 2])> {
    let clip = project.playback_range(duration_us);
    let tl_dur = project.timeline_duration_us(duration_us);
    match time_basis {
        TimeBasis::Timeline => {
            let [start, end] = range_us.unwrap_or([0, tl_dur]);
            ensure!(
                start >= 0 && start < end && end <= tl_dur,
                "タイムライン区間 [{start}, {end}) が範囲 [0, {tl_dur}) 外です"
            );
            Ok((
                [start, end],
                [start + clip.source_start_us, end + clip.source_start_us],
            ))
        }
        TimeBasis::Source => {
            let [start, end] = range_us.unwrap_or([clip.source_start_us, clip.source_end_us]);
            ensure!(
                start >= 0 && start < end && end <= duration_us,
                "素材区間 [{start}, {end}) が範囲 [0, {duration_us}) 外です"
            );
            Ok(([start, end], [start, end]))
        }
    }
}

pub fn active_subtitles_at(
    project: &Project,
    duration_us: i64,
    timeline_us: i64,
) -> Vec<ActiveSubtitleObservation> {
    active_subtitles_at_indexed(project, duration_us, timeline_us, None)
}

pub fn active_subtitles_at_indexed(
    project: &Project,
    duration_us: i64,
    timeline_us: i64,
    caption_index: Option<&CaptionIntervalIndex>,
) -> Vec<ActiveSubtitleObservation> {
    let range = project.playback_range(duration_us);
    let font_scale = f64::from(project.subtitle_style.font_size) / 360.0;
    let observe = |caption: &Caption| -> Option<ActiveSubtitleObservation> {
        if caption.text.is_empty() {
            return None;
        }
        let lines: Vec<&str> = caption.text.lines().collect();
        let line_count = lines.len().max(1);
        let max_chars = lines
            .iter()
            .map(|line| line.chars().count())
            .max()
            .unwrap_or(0);
        let est_w = (max_chars as f64 * font_scale * 0.56).clamp(0.12, 0.96);
        let est_h = (line_count as f64 * font_scale * 1.35).clamp(0.06, 0.45);
        let overflow_warning = max_chars > 28 || line_count > 2 || est_w > 0.90;
        Some(ActiveSubtitleObservation {
            id: caption.id.clone(),
            speaker: caption.speaker.clone(),
            text: caption.text.clone(),
            bbox_norm: BboxNorm {
                x: round_n(((1.0 - est_w) / 2.0).max(0.02), 3),
                y: round_n((0.94 - est_h).max(0.05), 3),
                w: round_n(est_w, 3),
                h: round_n(est_h, 3),
            },
            line_count,
            overflow_warning,
        })
    };

    if let Some(index) = caption_index {
        let query_us = if project.captions_use_source_time {
            timeline_us.saturating_add(range.source_start_us)
        } else {
            timeline_us
        };
        return index
            .active_rows_at(query_us)
            .into_iter()
            .filter_map(|row| project.captions.get(row).and_then(observe))
            .collect();
    }

    project
        .captions
        .iter()
        .filter_map(|caption| {
            let (tl_start, tl_end, _, _) = caption_times(project, range, caption);
            if timeline_us >= tl_start && timeline_us < tl_end {
                observe(caption)
            } else {
                None
            }
        })
        .collect()
}

pub struct FrameInspectParams<'a> {
    pub time_basis: TimeBasis,
    pub timestamps_us: &'a [i64],
    pub width: u32,
    pub format: ImageFormat,
    pub quality: u8,
    pub render_subtitles: bool,
    pub apply_canvas: bool,
    pub show_guides: bool,
    pub contact_sheet: bool,
}

pub fn inspect_video_frames(
    project: &Project,
    duration_us: i64,
    params: &FrameInspectParams<'_>,
) -> Result<FrameInspectionOutput> {
    inspect_video_frames_indexed(project, duration_us, params, None)
}

pub fn inspect_video_frames_indexed(
    project: &Project,
    duration_us: i64,
    params: &FrameInspectParams<'_>,
    caption_index: Option<&CaptionIntervalIndex>,
) -> Result<FrameInspectionOutput> {
    ensure!(
        (1..=9).contains(&params.timestamps_us.len()),
        "timestamps_us は 1〜9 点で指定してください"
    );
    ensure!(
        project.video.is_file(),
        "元動画が見つかりません ({})",
        project.video.display()
    );
    let width = params.width.clamp(64, 1280);
    let quality = params.quality.clamp(1, 100);
    let workdir =
        tempfile::tempdir().context("フレーム抽出用の一時ディレクトリを作成できません")?;
    let mut frame_paths = Vec::with_capacity(params.timestamps_us.len());
    let mut observations = Vec::with_capacity(params.timestamps_us.len());

    for (index, &requested_us) in params.timestamps_us.iter().enumerate() {
        let (timeline_us, source_us, clip_id, video_path) =
            resolve_point_detail(project, duration_us, params.time_basis, requested_us)?;
        let active_subtitles =
            active_subtitles_at_indexed(project, duration_us, timeline_us, caption_index);
        let frame_png = workdir.path().join(format!("frame_{index}.png"));
        render_single_frame_png(
            workdir.path(),
            project,
            &video_path,
            source_us,
            &active_subtitles,
            width,
            params.render_subtitles,
            params.apply_canvas,
            params.show_guides,
            &frame_png,
        )?;
        let gray = decode_gray_thumb(&frame_png)?;
        let mean_luma = if gray.is_empty() {
            0.0
        } else {
            gray.iter().map(|&b| f64::from(b) / 255.0).sum::<f64>() / gray.len() as f64
        };
        observations.push(FrameObservation {
            requested_us,
            actual_pts_us: requested_us,
            clip_id,
            source_pts_us: source_us,
            active_subtitles,
            visual_stats: VisualStats {
                mean_luma: round_n(mean_luma, 3),
                is_black_frame: mean_luma < 0.02,
            },
        });
        frame_paths.push(frame_png);
    }

    let use_contact_sheet = params.contact_sheet && frame_paths.len() > 1;
    let final_path = workdir
        .path()
        .join(format!("output.{}", params.format.extension()));
    if use_contact_sheet {
        let count = frame_paths.len();
        let cols = if count <= 4 { 2 } else { 3 };
        let rows = count.div_ceil(cols);
        let mut cmd = Command::new(ffmpeg_on_path()?);
        cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
        for path in &frame_paths {
            cmd.arg("-i").arg(path);
        }
        let inputs: String = (0..count).map(|i| format!("[{i}:v]")).collect();
        let filter = format!("{inputs}concat=n={count}:v=1:a=0,tile={cols}x{rows}");
        cmd.args(["-filter_complex", &filter, "-frames:v", "1"]);
        apply_image_encode_args(&mut cmd, params.format, quality);
        cmd.arg(&final_path);
        run_ffmpeg_checked(cmd, "コンタクトシートの結合に失敗しました")?;
    } else {
        encode_image_from_png(&frame_paths[0], &final_path, params.format, quality)?;
    }

    let (out_w, out_h) = probe_image_dimensions(&final_path)?;
    let image_bytes = fs::read(&final_path)?;
    Ok(FrameInspectionOutput {
        image_bytes,
        mime_type: params.format.mime_type(),
        format: params.format.as_str(),
        layout: if use_contact_sheet {
            "contact_sheet"
        } else {
            "single"
        },
        width: out_w,
        height: out_h,
        frames: observations,
    })
}

pub struct CompareFramesParams<'a> {
    pub timestamps_us: &'a [i64],
    pub width: u32,
    pub format: ImageFormat,
    pub quality: u8,
    pub render_subtitles: bool,
    pub apply_canvas: bool,
}

pub fn compare_proposal_frames(
    committed: &Project,
    proposed: &Project,
    duration_us: i64,
    params: &CompareFramesParams<'_>,
) -> Result<FrameComparisonOutput> {
    ensure!(
        (1..=4).contains(&params.timestamps_us.len()),
        "compare_proposal_frames の timestamps_us は 1〜4 点で指定してください"
    );
    let width = params.width.clamp(64, 1280);
    let quality = params.quality.clamp(1, 100);
    let workdir =
        tempfile::tempdir().context("比較フレーム用の一時ディレクトリを作成できません")?;
    let mut pair_paths = Vec::with_capacity(params.timestamps_us.len());
    let mut comparisons = Vec::with_capacity(params.timestamps_us.len());

    for (index, &requested_us) in params.timestamps_us.iter().enumerate() {
        let (before_tl, before_src, _, before_video) =
            resolve_point_detail(committed, duration_us, TimeBasis::Timeline, requested_us)?;
        let (after_tl, after_src, _, after_video) =
            resolve_point_detail(proposed, duration_us, TimeBasis::Timeline, requested_us)?;
        let before_subs = active_subtitles_at(committed, duration_us, before_tl);
        let after_subs = active_subtitles_at(proposed, duration_us, after_tl);
        let before_png = workdir.path().join(format!("before_{index}.png"));
        let after_png = workdir.path().join(format!("after_{index}.png"));
        render_single_frame_png(
            workdir.path(),
            committed,
            &before_video,
            before_src,
            &before_subs,
            width,
            params.render_subtitles,
            params.apply_canvas,
            false,
            &before_png,
        )?;
        render_single_frame_png(
            workdir.path(),
            proposed,
            &after_video,
            after_src,
            &after_subs,
            width,
            params.render_subtitles,
            params.apply_canvas,
            false,
            &after_png,
        )?;
        let before_gray = decode_gray_thumb(&before_png)?;
        let after_gray = decode_gray_thumb(&after_png)?;
        let mean_abs_diff = if before_gray.is_empty() || before_gray.len() != after_gray.len() {
            0.0
        } else {
            before_gray
                .iter()
                .zip(&after_gray)
                .map(|(&a, &b)| (f64::from(a) - f64::from(b)).abs() / 255.0)
                .sum::<f64>()
                / before_gray.len() as f64
        };
        let subtitles_changed = before_subs
            .iter()
            .map(|s| (&s.id, &s.text))
            .collect::<Vec<_>>()
            != after_subs
                .iter()
                .map(|s| (&s.id, &s.text))
                .collect::<Vec<_>>();

        let pair_png = workdir.path().join(format!("pair_{index}.png"));
        let mut hstack = Command::new(ffmpeg_on_path()?);
        hstack
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
            .arg("-i")
            .arg(&before_png)
            .arg("-i")
            .arg(&after_png)
            .args([
                "-filter_complex",
                "[1:v][0:v]scale2ref=w='trunc(oh*mdar/2)*2':h=ih[after_s][before_s];[before_s][after_s]hstack=inputs=2",
                "-frames:v",
                "1",
            ])
            .arg(&pair_png);
        run_ffmpeg_checked(hstack, "Before/After フレームの並置に失敗しました")?;
        pair_paths.push(pair_png);

        comparisons.push(FrameComparisonEntry {
            requested_us,
            source_pts_us: after_src,
            mean_abs_diff: round_n(mean_abs_diff, 4),
            subtitles_changed,
            before_subtitles: before_subs,
            after_subtitles: after_subs,
        });
    }

    let final_path = workdir
        .path()
        .join(format!("compare.{}", params.format.extension()));
    if pair_paths.len() == 1 {
        encode_image_from_png(&pair_paths[0], &final_path, params.format, quality)?;
    } else {
        let count = pair_paths.len();
        let mut vstack = Command::new(ffmpeg_on_path()?);
        vstack.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"]);
        for path in &pair_paths {
            vstack.arg("-i").arg(path);
        }
        let inputs: String = (0..count).map(|i| format!("[{i}:v]")).collect();
        let filter = format!("{inputs}vstack=inputs={count}");
        vstack.args(["-filter_complex", &filter, "-frames:v", "1"]);
        apply_image_encode_args(&mut vstack, params.format, quality);
        vstack.arg(&final_path);
        run_ffmpeg_checked(vstack, "比較画像の縦結合に失敗しました")?;
    }

    let (out_w, out_h) = probe_image_dimensions(&final_path)?;
    let image_bytes = fs::read(&final_path)?;
    Ok(FrameComparisonOutput {
        image_bytes,
        mime_type: params.format.mime_type(),
        format: params.format.as_str(),
        width: out_w,
        height: out_h,
        comparisons,
    })
}

pub struct LoudnessParams<'a> {
    pub time_basis: TimeBasis,
    pub range_us: Option<[i64; 2]>,
    pub scope: &'a str,
    pub include_short_term_series: bool,
    pub series_step_ms: i64,
    pub clipping_threshold_dbtp: f64,
}

pub fn measure_audio_loudness(
    project: &Project,
    duration_us: i64,
    params: &LoudnessParams<'_>,
) -> Result<LoudnessMetrics> {
    measure_audio_loudness_cached(project, duration_us, params, None)
}

pub fn measure_audio_loudness_cached(
    project: &Project,
    duration_us: i64,
    params: &LoudnessParams<'_>,
    cache: Option<&SessionRuntime>,
) -> Result<LoudnessMetrics> {
    let ([req_start, req_end], [src_start, src_end]) =
        resolve_range_us(project, duration_us, params.time_basis, params.range_us)?;
    let win_len_us = req_end - req_start;
    ensure!(win_len_us > 0, "計測区間は正の長さが必要です");

    let selected = select_scope_tracks(project, params.scope)?;
    let selected_tracks = match &selected {
        SelectedAudio::Tracks(tracks) => Some(tracks.as_slice()),
        SelectedAudio::VideoAudio => None,
    };
    let cache_key = cache.map(|_| {
        loudness_cache_key(
            project,
            duration_us,
            selected_tracks,
            params.time_basis,
            [req_start, req_end],
            [src_start, src_end],
            params.include_short_term_series,
            params.series_step_ms,
            params.clipping_threshold_dbtp,
        )
    });
    if let (Some(runtime), Some(key)) = (cache, cache_key.as_deref())
        && let Some(cached) = runtime.get_loudness(key)
    {
        return Ok(cached);
    }

    let (mut loudnorm_cmd, mixed_label) = build_audio_render_command(
        project,
        duration_us,
        &selected,
        params.time_basis,
        [req_start, req_end],
        [src_start, src_end],
    )?;
    let loudnorm_graph =
        format!("{mixed_label}loudnorm=I=-14:TP=-1.0:LRA=11:print_format=json[out_ln]");
    let loudnorm_out = run_audio_filter_command(
        &mut loudnorm_cmd,
        &loudnorm_graph,
        &["-map", "[out_ln]", "-f", "null", "-"],
        "loudnorm 計測に失敗しました",
    )?;
    let loudnorm_stderr = String::from_utf8_lossy(&loudnorm_out.stderr);
    let ln = parse_loudnorm_json(&loudnorm_stderr)?;

    let (mut detail_cmd, mixed_label_2) = build_audio_render_command(
        project,
        duration_us,
        &selected,
        params.time_basis,
        [req_start, req_end],
        [src_start, src_end],
    )?;
    let detail_graph = format!(
        "{mixed_label_2}asplit=2[eb_in][pcm_out];[eb_in]ebur128=peak=true+sample,anullsink"
    );
    let detail_out = run_audio_filter_command(
        &mut detail_cmd,
        &detail_graph,
        &[
            "-map",
            "[pcm_out]",
            "-f",
            "f32le",
            "-ar",
            "48000",
            "-ac",
            "2",
            "pipe:1",
        ],
        "ebur128/PCM 計測に失敗しました",
    )?;
    let ebur_stderr = String::from_utf8_lossy(&detail_out.stderr);
    let ebur_frames = parse_ebur128_frames(&ebur_stderr);

    let pcm_samples: Vec<f32> = detail_out
        .stdout
        .as_chunks::<4>()
        .0
        .iter()
        .map(|chunk| f32::from_le_bytes(*chunk))
        .collect();
    let (sample_peak_dbfs, noise_floor_dbfs, mut clipping_spans) =
        analyze_f32_stereo_pcm(&pcm_samples, req_start, params.clipping_threshold_dbtp);

    // Also include any 100ms ebur128 frame where oversampled true peak exceeded the threshold.
    for frame in &ebur_frames {
        if frame.frame_true_peak_dbtp >= params.clipping_threshold_dbtp {
            let start_us = req_start + (frame.time_s * SECOND as f64).round() as i64 - 100_000;
            let start_us = start_us.max(req_start);
            let end_us = (start_us + 100_000).min(req_start + win_len_us);
            clipping_spans.push(ClippingSpan {
                start_us,
                end_us,
                max_dbtp: round_n(frame.frame_true_peak_dbtp, 2),
            });
        }
    }
    clipping_spans = merge_clipping_spans(clipping_spans, MAX_CLIPPING_SPANS);

    let momentary_max_lufs = ebur_frames
        .iter()
        .map(|frame| frame.momentary_lufs)
        .filter(|value| *value > -70.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let momentary_max_lufs = if momentary_max_lufs.is_finite() {
        momentary_max_lufs
    } else {
        ln.integrated_lufs
    };

    let valid_short_terms: Vec<f64> = ebur_frames
        .iter()
        .map(|frame| frame.short_term_lufs)
        .filter(|value| *value > -70.0)
        .collect();
    let (short_term_max_lufs, short_term_min_lufs) = if valid_short_terms.is_empty() {
        (momentary_max_lufs, ln.integrated_lufs)
    } else {
        let max = valid_short_terms
            .iter()
            .copied()
            .fold(f64::NEG_INFINITY, f64::max);
        let min = valid_short_terms
            .iter()
            .copied()
            .fold(f64::INFINITY, f64::min);
        (max, min)
    };

    let short_term_series = if params.include_short_term_series {
        let step_ms = params.series_step_ms.max(200);
        let step_s = step_ms as f64 / 1000.0;
        let mut next_t = 0.0;
        let mut series = Vec::new();
        for frame in &ebur_frames {
            if frame.time_s + 1e-6 >= next_t && series.len() < MAX_SERIES_POINTS {
                series.push(ShortTermPoint {
                    offset_us: req_start + (frame.time_s * SECOND as f64).round() as i64,
                    short_term_lufs: round_n(frame.short_term_lufs.max(FLOOR_DB), 2),
                    momentary_lufs: round_n(frame.momentary_lufs.max(FLOOR_DB), 2),
                });
                next_t += step_s;
            }
        }
        Some(series)
    } else {
        None
    };

    let metrics = LoudnessMetrics {
        standard: LOUDNESS_STANDARD,
        integrated_lufs: round_n(ln.integrated_lufs, 2),
        short_term_max_lufs: round_n(short_term_max_lufs, 2),
        short_term_min_lufs: round_n(short_term_min_lufs, 2),
        momentary_max_lufs: round_n(momentary_max_lufs, 2),
        loudness_range_lu: round_n(ln.loudness_range_lu, 2),
        true_peak_dbtp: round_n(ln.true_peak_dbtp, 2),
        sample_peak_dbfs: round_n(sample_peak_dbfs, 2),
        noise_floor_dbfs: round_n(noise_floor_dbfs, 2),
        clipping_spans,
        short_term_series,
    };
    if let (Some(runtime), Some(key)) = (cache, cache_key.as_deref()) {
        runtime.put_loudness(key, &metrics);
    }
    Ok(metrics)
}

pub const PLAYBACK_SAMPLE_RATE: u32 = 48_000;
pub const PLAYBACK_CHANNELS: u16 = 2;

/// Renders the timeline mix over `range_us` as interleaved little-endian 16-bit PCM
/// (`PLAYBACK_SAMPLE_RATE` Hz, `PLAYBACK_CHANNELS` channels) with the same graph the loudness
/// measurement uses, so what is played is what is measured.
pub fn render_playback_pcm(
    project: &Project,
    duration_us: i64,
    range_us: [i64; 2],
) -> Result<Vec<u8>> {
    let ([req_start, req_end], [src_start, src_end]) =
        resolve_range_us(project, duration_us, TimeBasis::Timeline, Some(range_us))?;
    let selected = select_scope_tracks(project, "mix")?;
    let (mut cmd, mixed_label) = build_audio_render_command(
        project,
        duration_us,
        &selected,
        TimeBasis::Timeline,
        [req_start, req_end],
        [src_start, src_end],
    )?;
    let graph = format!(
        "{mixed_label}aformat=sample_fmts=s16:sample_rates=48000:channel_layouts=stereo[pcm]"
    );
    let output = run_audio_filter_command(
        &mut cmd,
        &graph,
        &[
            "-map", "[pcm]", "-f", "s16le", "-ar", "48000", "-ac", "2", "pipe:1",
        ],
        "再生用 PCM の生成に失敗しました",
    )?;
    Ok(output.stdout)
}

pub struct WaveformParams<'a> {
    pub time_basis: TimeBasis,
    pub range_us: Option<[i64; 2]>,
    pub track_id: &'a str,
    pub requested_bin_ms: i64,
    pub silence_threshold_dbfs: f64,
    pub min_silence_ms: i64,
    pub compare_subtitle_ids: &'a [String],
}

pub fn analyze_waveform_and_speech(
    project: &Project,
    duration_us: i64,
    params: &WaveformParams<'_>,
) -> Result<WaveformAnalysis> {
    analyze_waveform_and_speech_cached(project, duration_us, params, None, None)
}

pub fn analyze_waveform_and_speech_cached(
    project: &Project,
    duration_us: i64,
    params: &WaveformParams<'_>,
    cache: Option<&SessionRuntime>,
    caption_index: Option<&CaptionIntervalIndex>,
) -> Result<WaveformAnalysis> {
    let ([req_start, req_end], [src_start, src_end]) =
        resolve_range_us(project, duration_us, params.time_basis, params.range_us)?;
    let win_len_us = req_end - req_start;
    ensure!(win_len_us > 0, "解析区間は正の長さが必要です");

    let selected = select_scope_tracks(project, params.track_id)?;
    let selected_tracks = match &selected {
        SelectedAudio::Tracks(tracks) => Some(tracks.as_slice()),
        SelectedAudio::VideoAudio => None,
    };
    let cache_key = cache.map(|_| {
        waveform_cache_key(
            project,
            duration_us,
            selected_tracks,
            params.time_basis,
            [req_start, req_end],
            [src_start, src_end],
            params.requested_bin_ms,
            params.silence_threshold_dbfs,
            params.min_silence_ms,
        )
    });

    let audio_data = if let (Some(runtime), Some(key)) = (cache, cache_key.as_deref())
        && let Some(cached) = runtime.get_waveform_audio(key)
    {
        cached
    } else {
        let (mut cmd, mixed_label) = build_audio_render_command(
            project,
            duration_us,
            &selected,
            params.time_basis,
            [req_start, req_end],
            [src_start, src_end],
        )?;
        let graph = format!("{mixed_label}aresample=16000,pan=mono|c0=0.5*c0+0.5*c1[mono]");
        let output = run_audio_filter_command(
            &mut cmd,
            &graph,
            &[
                "-map", "[mono]", "-f", "s16le", "-ar", "16000", "-ac", "1", "pipe:1",
            ],
            "PCM デコードに失敗しました",
        )?;
        let samples: Vec<i16> = output
            .stdout
            .as_chunks::<2>()
            .0
            .iter()
            .map(|chunk| i16::from_le_bytes(*chunk))
            .collect();

        let total_ms = (win_len_us / 1000).max(1);
        let mut bin_ms = params.requested_bin_ms.clamp(10, 500);
        if total_ms / bin_ms > MAX_WAVEFORM_BINS as i64 {
            bin_ms = (total_ms + MAX_WAVEFORM_BINS as i64 - 1) / MAX_WAVEFORM_BINS as i64;
        }
        let samples_per_bin = ((bin_ms * 16).max(1)) as usize;
        let mut bins = Vec::with_capacity(MAX_WAVEFORM_BINS);
        for (idx, chunk) in samples
            .chunks(samples_per_bin)
            .take(MAX_WAVEFORM_BINS)
            .enumerate()
        {
            let (rms_db, peak_db) = s16_chunk_levels(chunk);
            bins.push(WaveformBin {
                offset_us: req_start + idx as i64 * bin_ms * 1000,
                rms_dbfs: round_n(rms_db, 2),
                peak_dbfs: round_n(peak_db, 2),
            });
        }

        const FRAME_MS: i64 = 10;
        const FRAME_SAMPLES: usize = 160;
        let frame_levels: Vec<(f64, f64)> = samples
            .chunks(FRAME_SAMPLES)
            .map(s16_chunk_levels)
            .collect();
        let min_silence_frames = (params.min_silence_ms.max(10) / FRAME_MS).max(1) as usize;

        let mut is_silent = vec![false; frame_levels.len()];
        let mut idx = 0;
        while idx < frame_levels.len() {
            if frame_levels[idx].0 < params.silence_threshold_dbfs {
                let start = idx;
                while idx < frame_levels.len()
                    && frame_levels[idx].0 < params.silence_threshold_dbfs
                {
                    idx += 1;
                }
                if idx - start >= min_silence_frames {
                    for flag in &mut is_silent[start..idx] {
                        *flag = true;
                    }
                }
            } else {
                idx += 1;
            }
        }

        let mut silence_segments = Vec::new();
        let mut speech_segments = Vec::new();
        let mut pos = 0;
        while pos < is_silent.len() {
            let silent = is_silent[pos];
            let start = pos;
            while pos < is_silent.len() && is_silent[pos] == silent {
                pos += 1;
            }
            let seg_start_us = req_start + start as i64 * FRAME_MS * 1000;
            let seg_end_us = (req_start + pos as i64 * FRAME_MS * 1000).min(req_end);
            if silent {
                silence_segments.push(SilenceSegment {
                    start_us: seg_start_us,
                    end_us: seg_end_us,
                });
            } else {
                // Trim leading/trailing sub-threshold frames inside non-silence span to pinpoint onset.
                let active_start = (start..pos)
                    .find(|&f| frame_levels[f].0 >= params.silence_threshold_dbfs)
                    .unwrap_or(start);
                let active_end = (start..pos)
                    .rev()
                    .find(|&f| frame_levels[f].0 >= params.silence_threshold_dbfs)
                    .map_or(pos, |f| f + 1);
                let peak_dbfs = (active_start..active_end)
                    .map(|f| frame_levels[f].1)
                    .fold(FLOOR_DB, f64::max);
                let max_rms = (active_start..active_end)
                    .map(|f| frame_levels[f].0)
                    .fold(FLOOR_DB, f64::max);
                if max_rms >= params.silence_threshold_dbfs {
                    let onset_us = req_start + active_start as i64 * FRAME_MS * 1000;
                    let end_us = (req_start + active_end as i64 * FRAME_MS * 1000).min(req_end);
                    let snr = (max_rms - params.silence_threshold_dbfs).max(0.0);
                    let confidence = (0.55 + (snr / 40.0) * 0.44).clamp(0.55, 0.99);
                    speech_segments.push(SpeechSegment {
                        start_us: onset_us,
                        end_us,
                        onset_us,
                        peak_dbfs: round_n(peak_dbfs, 2),
                        confidence: round_n(confidence, 2),
                    });
                }
            }
        }

        let computed = CachedWaveformAudio {
            bin_ms,
            bins,
            speech_segments,
            silence_segments,
        };
        if let (Some(runtime), Some(key)) = (cache, cache_key.as_deref()) {
            runtime.put_waveform_audio(key, &computed);
        }
        computed
    };

    let CachedWaveformAudio {
        bin_ms,
        bins,
        speech_segments,
        silence_segments,
    } = audio_data;

    let clip = project.playback_range(duration_us);
    let fallback_by_id: Option<HashMap<&str, usize>> =
        if caption_index.is_none() && params.compare_subtitle_ids.len() > 4 {
            Some(
                project
                    .captions
                    .iter()
                    .enumerate()
                    .map(|(row, c)| (c.id.as_str(), row))
                    .collect(),
            )
        } else {
            None
        };
    let mut subtitle_alignment = Vec::new();
    for subtitle_id in params.compare_subtitle_ids {
        let caption = if let Some(index) = caption_index {
            index
                .row_by_id(subtitle_id)
                .and_then(|row| project.captions.get(row))
        } else if let Some(map) = &fallback_by_id {
            map.get(subtitle_id.as_str())
                .and_then(|&row| project.captions.get(row))
        } else {
            project.captions.iter().find(|c| c.id == *subtitle_id)
        };
        let Some(caption) = caption else {
            bail!("比較対象の字幕が見つかりません: {subtitle_id}");
        };
        let (tl_start, tl_end, src_sub_start, src_sub_end) = caption_times(project, clip, caption);
        let (sub_start_us, sub_end_us) = match params.time_basis {
            TimeBasis::Timeline => (tl_start, tl_end),
            TimeBasis::Source => (src_sub_start, src_sub_end),
        };
        let nearest = find_nearest_speech_segment(&speech_segments, sub_start_us, sub_end_us);
        match nearest {
            Some(seg) => {
                let onset_delta_us = sub_start_us - seg.onset_us;
                let offset_delta_us = sub_end_us - seg.end_us;
                let delta_ms = (onset_delta_us.abs() + 500) / 1000;
                let note = if onset_delta_us < -5_000 {
                    format!("字幕開始が発話立ち上がりより {delta_ms}ms 早い")
                } else if onset_delta_us > 5_000 {
                    format!("字幕開始が発話立ち上がりより {delta_ms}ms 遅い")
                } else {
                    "字幕開始は発話立ち上がりとほぼ一致".to_owned()
                };
                subtitle_alignment.push(SubtitleAlignment {
                    subtitle_id: subtitle_id.clone(),
                    subtitle_start_us: sub_start_us,
                    subtitle_end_us: sub_end_us,
                    nearest_speech_onset_us: Some(seg.onset_us),
                    nearest_speech_end_us: Some(seg.end_us),
                    onset_delta_us: Some(onset_delta_us),
                    offset_delta_us: Some(offset_delta_us),
                    note,
                });
            }
            None => {
                subtitle_alignment.push(SubtitleAlignment {
                    subtitle_id: subtitle_id.clone(),
                    subtitle_start_us: sub_start_us,
                    subtitle_end_us: sub_end_us,
                    nearest_speech_onset_us: None,
                    nearest_speech_end_us: None,
                    onset_delta_us: None,
                    offset_delta_us: None,
                    note: "対象区間内に発話区間が検出されませんでした".to_owned(),
                });
            }
        }
    }

    Ok(WaveformAnalysis {
        track_id: params.track_id.to_owned(),
        time_basis: params.time_basis,
        range_us: [req_start, req_end],
        bin_ms,
        bins,
        speech_segments,
        silence_segments,
        subtitle_alignment,
    })
}

pub fn ffmpeg_graph_dryrun(
    project: &Project,
    duration_us: i64,
    range_us: Option<[i64; 2]>,
) -> Result<String> {
    project.validate()?;
    let ([req_start, req_end], [src_start, src_end]) =
        resolve_range_us(project, duration_us, TimeBasis::Timeline, range_us)?;
    let win_len_us = req_end - req_start;
    if !project.audio.is_empty() {
        let selected = select_scope_tracks(project, "mix")?;
        let (mut cmd, mixed_label) = build_audio_render_command(
            project,
            duration_us,
            &selected,
            TimeBasis::Timeline,
            [req_start, req_end],
            [src_start, src_end],
        )?;
        let graph = format!("{mixed_label}anull[dry]");
        run_audio_filter_command(
            &mut cmd,
            &graph,
            &["-map", "[dry]", "-f", "null", "-"],
            "FFmpeg 音声ドライランに失敗しました",
        )?;
    }

    let mut vf_parts = Vec::new();
    if project.canvas.aspect_ratio != CanvasAspect::Source {
        vf_parts.push(project.canvas.video_filter());
    }
    for node in project
        .processing_graph
        .nodes
        .iter()
        .filter(|n| n.kind == GraphNodeKind::Video)
    {
        vf_parts.push(node.to_ffmpeg_filter()?);
    }

    let mut video_cmd = Command::new(ffmpeg_on_path()?);
    video_cmd
        .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
        .args([
            "-ss",
            &seconds_str(src_start.min(duration_us.saturating_sub(1).max(0))),
            "-t",
            &seconds_str(win_len_us.min(2 * SECOND)),
            "-i",
        ])
        .arg(&project.video);
    if !vf_parts.is_empty() {
        video_cmd.args(["-vf", &vf_parts.join(",")]);
    }
    video_cmd.args(["-an", "-f", "null", "-"]);
    run_ffmpeg_checked(video_cmd, "FFmpeg 映像ドライランに失敗しました")?;
    Ok(format!(
        "FFmpeg ドライラン正常終了 ({:.2}s, ノード {} 件)",
        win_len_us as f64 / SECOND as f64,
        project.processing_graph.nodes.len()
    ))
}

enum SelectedAudio<'a> {
    Tracks(Vec<&'a Track>),
    VideoAudio,
}

fn select_scope_tracks<'a>(project: &'a Project, scope: &str) -> Result<SelectedAudio<'a>> {
    if scope == "mix" {
        if project.audio.is_empty() {
            return Ok(SelectedAudio::VideoAudio);
        }
        return Ok(SelectedAudio::Tracks(project.audio.iter().collect()));
    }
    let track = project
        .audio
        .iter()
        .find(|track| track.name == scope)
        .with_context(|| format!("音声トラックが見つかりません: {scope}"))?;
    Ok(SelectedAudio::Tracks(vec![track]))
}

/// Computes the timeline-ordered audio slices overlapping `[req_start, req_end)` from `video_clips`.
struct AudioSlice {
    source_start_us: i64,
    source_dur_us: i64,
    timeline_dur_us: i64,
    speed: f64,
    silence: bool,
}

fn build_timeline_audio_slices(
    clips: &[VideoClip],
    req_start: i64,
    req_end: i64,
) -> Vec<AudioSlice> {
    let mut slices = Vec::new();
    let mut cursor = req_start;
    for clip in clips {
        let c_start = clip.timeline_start_us;
        let c_end = clip.timeline_end_us();
        if c_end <= cursor || c_start >= req_end {
            continue;
        }
        if c_start > cursor {
            let gap = c_start - cursor;
            slices.push(AudioSlice {
                source_start_us: 0,
                source_dur_us: gap,
                timeline_dur_us: gap,
                speed: 1.0,
                silence: true,
            });
            cursor = c_start;
        }
        let seg_start = cursor.max(c_start);
        let seg_end = req_end.min(c_end);
        if seg_end > seg_start {
            let src_start = clip
                .timeline_to_source_us(seg_start)
                .unwrap_or(clip.source_start_us);
            let src_end = clip
                .timeline_to_source_us(seg_end)
                .unwrap_or(clip.source_end_us);
            let src_dur = (src_end - src_start).max(1);
            slices.push(AudioSlice {
                source_start_us: src_start,
                source_dur_us: src_dur,
                timeline_dur_us: seg_end - seg_start,
                speed: clip.speed,
                silence: false,
            });
            cursor = seg_end;
        }
    }
    if cursor < req_end {
        let gap = req_end - cursor;
        slices.push(AudioSlice {
            source_start_us: 0,
            source_dur_us: gap,
            timeline_dur_us: gap,
            speed: 1.0,
            silence: true,
        });
    }
    slices
}

/// Returns `(cmd, filter_prefix)` where `filter_prefix` ends with `[mixed]` (float32 48 kHz stereo)
/// so callers can append downstream filters.
fn build_audio_render_command(
    project: &Project,
    duration_us: i64,
    selected: &SelectedAudio<'_>,
    time_basis: TimeBasis,
    req_range: [i64; 2],
    src_range: [i64; 2],
) -> Result<(Command, String)> {
    let mut cmd = Command::new(ffmpeg_on_path()?);
    cmd.args(["-hide_banner", "-nostdin"]);
    let win_len_us = req_range[1] - req_range[0];
    let win_len_s = seconds_str(win_len_us);
    let mut filter_parts = Vec::new();
    let mut input_idx: usize = 0;

    let use_multi_clip = time_basis == TimeBasis::Timeline && !project.video_clips.is_empty();
    let video_clips = if use_multi_clip {
        project.effective_video_clips(duration_us)
    } else {
        Vec::new()
    };

    match selected {
        SelectedAudio::VideoAudio => {
            ensure!(
                project.video.is_file(),
                "元動画が見つかりません ({})",
                project.video.display()
            );
            cmd.args(["-ss", &seconds_str(src_range[0]), "-t", &win_len_s, "-i"])
                .arg(&project.video);
            filter_parts.push(format!(
                "[0:a]aformat=sample_fmts=flt:sample_rates=48000:channel_layouts=stereo,\
                 apad=whole_dur={win_len_s},atrim=0:{win_len_s},asetpts=PTS-STARTPTS[mixed_raw]"
            ));
        }
        SelectedAudio::Tracks(tracks) => {
            let mut labels = Vec::with_capacity(tracks.len());
            for (idx, track) in tracks.iter().enumerate() {
                ensure!(
                    track.path.is_file(),
                    "音声ファイルが見つかりません ({})",
                    track.path.display()
                );
                let raw_label = format!("t{idx}_raw");
                let out_label = format!("t{idx}");
                let muted = project.is_audio_track_muted(&track.name);

                if muted || track.gain == 0.0 {
                    filter_parts.push(format!(
                        "aevalsrc=0:c=stereo:s=48000:d={win_len_s}[{raw_label}]"
                    ));
                } else if use_multi_clip {
                    let slices =
                        build_timeline_audio_slices(&video_clips, req_range[0], req_range[1]);
                    let mut seg_labels = Vec::with_capacity(slices.len());
                    for (si, slice) in slices.iter().enumerate() {
                        let seg_label = format!("t{idx}_s{si}");
                        let seg_dur_s = seconds_str(slice.timeline_dur_us);
                        let file_start_us = (slice.source_start_us - track.offset_us).max(0);
                        let pad_lead_us = (track.offset_us - slice.source_start_us).max(0);
                        let read_len_us = (slice.source_dur_us - pad_lead_us).max(0);
                        if slice.silence || read_len_us == 0 {
                            filter_parts.push(format!(
                                "aevalsrc=0:c=stereo:s=48000:d={seg_dur_s}[{seg_label}]"
                            ));
                        } else {
                            cmd.args([
                                "-ss",
                                &seconds_str(file_start_us),
                                "-t",
                                &seconds_str(read_len_us),
                                "-i",
                            ])
                            .arg(&track.path);
                            let mut chain = format!(
                                "[{input_idx}:a]aformat=sample_fmts=flt:sample_rates=48000:channel_layouts=stereo,\
                                 volume={:.9}:precision=float",
                                track.gain
                            );
                            if pad_lead_us > 0 {
                                let delay_ms = (pad_lead_us + 500) / 1000;
                                chain.push_str(&format!(",adelay={delay_ms}:all=1"));
                            }
                            if (slice.speed - 1.0).abs() >= 1e-9 {
                                chain.push_str(&format!(",{}", atempo_chain(slice.speed)));
                            }
                            chain.push_str(&format!(
                                ",apad=whole_dur={seg_dur_s},atrim=0:{seg_dur_s},asetpts=PTS-STARTPTS[{seg_label}]"
                            ));
                            filter_parts.push(chain);
                            input_idx += 1;
                        }
                        seg_labels.push(format!("[{seg_label}]"));
                    }
                    if seg_labels.len() == 1 {
                        filter_parts.push(format!("{}anull[{raw_label}]", seg_labels[0]));
                    } else {
                        filter_parts.push(format!(
                            "{}concat=n={}:v=0:a=1[{raw_label}]",
                            seg_labels.concat(),
                            seg_labels.len()
                        ));
                    }
                } else {
                    let src_start_us = src_range[0];
                    let file_start_us = (src_start_us - track.offset_us).max(0);
                    let pad_lead_us = (track.offset_us - src_start_us).max(0);
                    let read_len_us = (win_len_us - pad_lead_us).max(0);
                    if read_len_us == 0 {
                        filter_parts.push(format!(
                            "aevalsrc=0:c=stereo:s=48000:d={win_len_s}[{raw_label}]"
                        ));
                    } else {
                        cmd.args([
                            "-ss",
                            &seconds_str(file_start_us),
                            "-t",
                            &seconds_str(read_len_us),
                            "-i",
                        ])
                        .arg(&track.path);
                        let mut chain = format!(
                            "[{input_idx}:a]aformat=sample_fmts=flt:sample_rates=48000:channel_layouts=stereo,\
                             volume={:.9}:precision=float",
                            track.gain
                        );
                        if pad_lead_us > 0 {
                            let delay_ms = (pad_lead_us + 500) / 1000;
                            chain.push_str(&format!(",adelay={delay_ms}:all=1"));
                        }
                        chain.push_str(&format!(
                            ",apad=whole_dur={win_len_s},atrim=0:{win_len_s},asetpts=PTS-STARTPTS[{raw_label}]"
                        ));
                        filter_parts.push(chain);
                        input_idx += 1;
                    }
                }

                let track_nodes = project
                    .processing_graph
                    .ordered_nodes_for(GraphNodeKind::Audio, Some(&track.name));
                if track_nodes.is_empty() {
                    filter_parts.push(format!("[{raw_label}]anull[{out_label}]"));
                } else {
                    let exprs = track_nodes
                        .iter()
                        .map(|n| n.to_ffmpeg_filter())
                        .collect::<Result<Vec<_>>>()?
                        .join(",");
                    filter_parts.push(format!("[{raw_label}]{exprs}[{out_label}]"));
                }
                labels.push(format!("[{out_label}]"));
            }

            if labels.len() == 1 {
                filter_parts.push(format!("{}anull[mixed_raw]", labels[0]));
            } else {
                filter_parts.push(format!(
                    "{}amix=inputs={}:duration=first:dropout_transition=0:normalize=0[mixed_raw]",
                    labels.concat(),
                    labels.len()
                ));
            }
        }
    }

    let mut mix_nodes = project
        .processing_graph
        .ordered_nodes_for(GraphNodeKind::Audio, Some("mix"));
    mix_nodes.extend(
        project
            .processing_graph
            .ordered_nodes_for(GraphNodeKind::Audio, None),
    );
    if mix_nodes.is_empty() {
        filter_parts.push("[mixed_raw]anull[mixed]".to_owned());
    } else {
        let exprs = mix_nodes
            .iter()
            .map(|n| n.to_ffmpeg_filter())
            .collect::<Result<Vec<_>>>()?
            .join(",");
        filter_parts.push(format!("[mixed_raw]{exprs}[mixed]"));
    }

    let prefix = format!("{};[mixed]", filter_parts.join(";"));
    Ok((cmd, prefix))
}

fn run_audio_filter_command(
    cmd: &mut Command,
    filter_complex: &str,
    tail_args: &[&str],
    context_msg: &str,
) -> Result<std::process::Output> {
    cmd.args(["-filter_complex", filter_complex])
        .args(tail_args)
        .stdin(Stdio::null());
    let output = cmd.output().with_context(|| context_msg.to_owned())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{context_msg}: {}", stderr.trim());
    }
    Ok(output)
}

#[allow(clippy::too_many_arguments)]
fn render_single_frame_png(
    workdir: &Path,
    project: &Project,
    video_path: &Path,
    source_us: i64,
    active_subtitles: &[ActiveSubtitleObservation],
    width: u32,
    render_subtitles: bool,
    apply_canvas: bool,
    show_guides: bool,
    output_png: &Path,
) -> Result<()> {
    let mut filters = Vec::new();
    if apply_canvas && project.canvas.aspect_ratio != CanvasAspect::Source {
        filters.push(project.canvas.video_filter());
    }
    for node in project
        .processing_graph
        .nodes
        .iter()
        .filter(|n| n.kind == GraphNodeKind::Video)
    {
        filters.push(node.to_ffmpeg_filter()?);
    }
    if apply_canvas && project.canvas.aspect_ratio == CanvasAspect::Portrait9x16 {
        let target_w = (width / 2).max(64) * 2;
        filters.push(format!("scale={target_w}:-2"));
    } else {
        filters.push(format!("scale={width}:-2"));
    }
    if render_subtitles && !active_subtitles.is_empty() {
        let captions: Vec<Caption> = active_subtitles
            .iter()
            .map(|sub| Caption {
                id: sub.id.clone(),
                start_us: 0,
                end_us: 5 * SECOND,
                speaker: sub.speaker.clone(),
                text: sub.text.clone(),
            })
            .collect();
        let ass_name = format!(
            "frame_{}.ass",
            output_png
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("cap")
        );
        let ass_content = caption_script_for_project(project, &captions, 5 * SECOND)?;
        fs::write(workdir.join(&ass_name), ass_content)?;
        filters.push(format!("ass=filename={ass_name}"));
    }
    if show_guides {
        filters
            .push("drawbox=x=iw*0.05:y=ih*0.05:w=iw*0.9:h=ih*0.9:color=yellow@0.6:t=2".to_owned());
    }
    let vf = filters.join(",");
    let extract = |hwaccel: &[&str]| -> Result<()> {
        let mut cmd = Command::new(ffmpeg_on_path()?);
        cmd.current_dir(workdir)
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
            .args(hwaccel)
            .args(["-ss", &seconds_str(source_us), "-i"])
            .arg(video_path)
            .args(["-frames:v", "1", "-vf", &vf])
            .arg(output_png);
        run_ffmpeg_checked(cmd, "フレーム抽出に失敗しました")
    };
    with_hwaccel_fallback(extract)
}

/// FFmpeg input options that request GPU decoding. Only Windows has a hardware path (D3D11VA);
/// every other platform returns no options, so its command line is unchanged.
pub fn hwaccel_input_args() -> &'static [&'static str] {
    #[cfg(windows)]
    {
        &["-hwaccel", "d3d11va"]
    }
    #[cfg(not(windows))]
    {
        &[]
    }
}

/// Runs `attempt` with the platform hardware decoder first and falls back to software decoding
/// when the hardware attempt fails (no GPU, unsupported codec, or driver error).
fn with_hwaccel_fallback(attempt: impl Fn(&[&str]) -> Result<()>) -> Result<()> {
    let hwaccel = hwaccel_input_args();
    if hwaccel.is_empty() {
        return attempt(&[]);
    }
    attempt(hwaccel).or_else(|_| attempt(&[]))
}

fn encode_image_from_png(
    input_png: &Path,
    output_path: &Path,
    format: ImageFormat,
    quality: u8,
) -> Result<()> {
    if format == ImageFormat::Png {
        fs::copy(input_png, output_path)?;
        return Ok(());
    }
    let mut cmd = Command::new(ffmpeg_on_path()?);
    cmd.args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
        .arg("-i")
        .arg(input_png)
        .args(["-frames:v", "1"]);
    apply_image_encode_args(&mut cmd, format, quality);
    cmd.arg(output_path);
    run_ffmpeg_checked(cmd, "フレーム画像のエンコードに失敗しました")
}

fn apply_image_encode_args(cmd: &mut Command, format: ImageFormat, quality: u8) {
    match format {
        ImageFormat::Jpeg => {
            // Map 1..=100 quality onto FFmpeg MJPEG q:v scale 31..=2.
            let qv = (31.0 - (f64::from(quality) / 100.0) * 29.0)
                .round()
                .clamp(2.0, 31.0) as u8;
            cmd.args(["-q:v", &qv.to_string()]);
        }
        ImageFormat::Webp => {
            cmd.args(["-quality", &quality.to_string()]);
        }
        ImageFormat::Png => {}
    }
}

fn decode_gray_thumb(image_path: &Path) -> Result<Vec<u8>> {
    let output = Command::new(ffmpeg_on_path()?)
        .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-i"])
        .arg(image_path)
        .args(["-vf", "scale=64:36,format=gray", "-f", "rawvideo", "pipe:1"])
        .stdin(Stdio::null())
        .output()
        .context("輝度統計用サムネイルのデコードに失敗しました")?;
    ensure!(output.status.success(), "輝度統計用デコードに失敗しました");
    Ok(output.stdout)
}

fn probe_image_dimensions(image_path: &Path) -> Result<(u32, u32)> {
    let output = Command::new(ffprobe_on_path()?)
        .args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "stream=width,height",
            "-of",
            "csv=p=0:s=x",
        ])
        .arg(image_path)
        .stdin(Stdio::null())
        .output()
        .context("出力画像サイズの取得に失敗しました")?;
    ensure!(
        output.status.success(),
        "ffprobe で画像サイズを取得できません"
    );
    let text = String::from_utf8_lossy(&output.stdout);
    let (w, h) = text
        .trim()
        .split_once('x')
        .context("出力画像サイズを解析できません")?;
    Ok((w.parse()?, h.parse()?))
}

fn run_ffmpeg_checked(mut cmd: Command, context_msg: &str) -> Result<()> {
    let output = cmd
        .stdin(Stdio::null())
        .output()
        .with_context(|| context_msg.to_owned())?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!("{context_msg}: {}", stderr.trim());
    }
    Ok(())
}

struct LoudnormJson {
    integrated_lufs: f64,
    true_peak_dbtp: f64,
    loudness_range_lu: f64,
}

fn parse_loudnorm_json(stderr: &str) -> Result<LoudnormJson> {
    let start = stderr
        .rfind('{')
        .context("loudnorm の JSON 出力が見つかりません")?;
    let end = stderr[start..]
        .find('}')
        .map(|offset| start + offset + 1)
        .context("loudnorm の JSON 出力が不完全です")?;
    let value: Value =
        serde_json::from_str(&stderr[start..end]).context("loudnorm JSON を解析できません")?;
    Ok(LoudnormJson {
        integrated_lufs: parse_ffmpeg_db(&value, "input_i")?,
        true_peak_dbtp: parse_ffmpeg_db(&value, "input_tp")?,
        loudness_range_lu: parse_ffmpeg_db(&value, "input_lra").unwrap_or(0.0).max(0.0),
    })
}

fn parse_ffmpeg_db(value: &Value, key: &str) -> Result<f64> {
    let raw = value
        .get(key)
        .and_then(Value::as_str)
        .with_context(|| format!("loudnorm JSON に {key} がありません"))?;
    if raw.eq_ignore_ascii_case("-inf") {
        return Ok(FLOOR_DB);
    }
    let parsed = raw
        .parse::<f64>()
        .with_context(|| format!("loudnorm の {key} が数値ではありません: {raw}"))?;
    if !parsed.is_finite() {
        Ok(FLOOR_DB)
    } else {
        Ok(parsed)
    }
}

struct EburFrame {
    time_s: f64,
    momentary_lufs: f64,
    short_term_lufs: f64,
    frame_true_peak_dbtp: f64,
}

fn parse_ebur128_frames(stderr: &str) -> Vec<EburFrame> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"t:\s*([0-9.]+)\s+TARGET:[^\n]*?M:\s*(-?[0-9.]+)\s+S:\s*(-?[0-9.]+)[^\n]*?FTPK:\s*(-?[0-9.]+)",
        )
        .unwrap()
    });
    re.captures_iter(stderr)
        .filter_map(|cap| {
            Some(EburFrame {
                time_s: cap[1].parse().ok()?,
                momentary_lufs: cap[2].parse().ok()?,
                short_term_lufs: cap[3].parse().ok()?,
                frame_true_peak_dbtp: cap[4].parse().ok()?,
            })
        })
        .collect()
}

fn analyze_f32_stereo_pcm(
    samples: &[f32],
    req_start_us: i64,
    clipping_threshold_dbtp: f64,
) -> (f64, f64, Vec<ClippingSpan>) {
    let mut peak_abs = 0.0_f64;
    let mut spans = Vec::new();
    let mut block_rms_dbs = Vec::new();

    // 10ms stereo blocks at 48 kHz = 480 frames = 960 f32 samples.
    const BLOCK_US: i64 = 10_000;
    const BLOCK_SAMPLES: usize = 960;
    for (idx, chunk) in samples.chunks(BLOCK_SAMPLES).enumerate() {
        let mut block_peak = 0.0_f64;
        let mut sum_sq = 0.0_f64;
        for &s in chunk {
            let v = f64::from(s).abs();
            if v > block_peak {
                block_peak = v;
            }
            sum_sq += v * v;
        }
        if block_peak > peak_abs {
            peak_abs = block_peak;
        }
        let rms = (sum_sq / chunk.len().max(1) as f64).sqrt();
        block_rms_dbs.push(linear_to_dbfs(rms));
        let block_peak_db = linear_to_dbfs(block_peak);
        if block_peak_db >= clipping_threshold_dbtp {
            let start_us = req_start_us + idx as i64 * BLOCK_US;
            spans.push(ClippingSpan {
                start_us,
                end_us: start_us + BLOCK_US,
                max_dbtp: round_n(block_peak_db, 2),
            });
        }
    }

    block_rms_dbs.sort_by(|a, b| a.total_cmp(b));
    let noise_floor_dbfs = if block_rms_dbs.is_empty() {
        FLOOR_DB
    } else {
        let p10 = block_rms_dbs.len() / 10;
        block_rms_dbs[p10]
    };

    (linear_to_dbfs(peak_abs), noise_floor_dbfs, spans)
}

fn merge_clipping_spans(mut spans: Vec<ClippingSpan>, limit: usize) -> Vec<ClippingSpan> {
    if spans.is_empty() {
        return spans;
    }
    spans.sort_by_key(|s| (s.start_us, s.end_us));
    let mut merged: Vec<ClippingSpan> = Vec::new();
    for span in spans {
        if let Some(last) = merged.last_mut()
            && span.start_us <= last.end_us + 20_000
        {
            last.end_us = last.end_us.max(span.end_us);
            last.max_dbtp = last.max_dbtp.max(span.max_dbtp);
            continue;
        }
        merged.push(span);
    }
    merged.truncate(limit);
    merged
}

fn s16_chunk_levels(chunk: &[i16]) -> (f64, f64) {
    if chunk.is_empty() {
        return (FLOOR_DB, FLOOR_DB);
    }
    let mut peak = 0.0_f64;
    let mut sum_sq = 0.0_f64;
    for &s in chunk {
        let v = (f64::from(s) / 32768.0).abs();
        if v > peak {
            peak = v;
        }
        sum_sq += v * v;
    }
    let rms = (sum_sq / chunk.len() as f64).sqrt();
    (linear_to_dbfs(rms), linear_to_dbfs(peak))
}

fn linear_to_dbfs(amplitude: f64) -> f64 {
    if !amplitude.is_finite() || amplitude <= 1e-5 {
        FLOOR_DB
    } else {
        (20.0 * amplitude.log10()).max(FLOOR_DB)
    }
}

fn find_nearest_speech_segment(
    segments: &[SpeechSegment],
    sub_start_us: i64,
    sub_end_us: i64,
) -> Option<&SpeechSegment> {
    if segments.is_empty() {
        return None;
    }
    let overlapping = segments
        .iter()
        .filter(|seg| seg.start_us < sub_end_us && seg.end_us > sub_start_us)
        .min_by_key(|seg| (seg.onset_us - sub_start_us).abs());
    overlapping.or_else(|| {
        segments
            .iter()
            .min_by_key(|seg| (seg.onset_us - sub_start_us).abs())
    })
}

fn parse_fraction(raw: &str) -> Option<f64> {
    let (num, den) = raw.split_once('/')?;
    let n: f64 = num.parse().ok()?;
    let d: f64 = den.parse().ok()?;
    if d == 0.0 { None } else { Some(n / d) }
}

pub fn seconds_str(micros: i64) -> String {
    let magnitude = micros.unsigned_abs();
    let sign = if micros < 0 { "-" } else { "" };
    format!(
        "{sign}{}.{:06}",
        magnitude / SECOND as u64,
        magnitude % SECOND as u64
    )
}

pub fn round_n(value: f64, decimals: u32) -> f64 {
    if !value.is_finite() {
        return FLOOR_DB;
    }
    let factor = 10_f64.powi(decimals as i32);
    (value * factor).round() / factor
}
