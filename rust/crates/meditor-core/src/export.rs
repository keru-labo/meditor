//! GUI-independent MP4 export snapshots and ASS subtitle script generation.

use crate::{
    audio_mix::write_export_mix,
    project::{
        AudioClip, CanvasAspect, CanvasFitMode, Caption, ClipRange, GraphNodeKind, ProcessingGraph,
        Project, SECOND, Track, VideoCanvas, VideoClip,
    },
    subtitle_style::{ResolvedSubtitleStyle, SubtitleStyle},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeSet,
    fs::{self, File},
    path::PathBuf,
    process::{Command, Stdio},
};

const CAPTION_HEADER: &str = "[Script Info]\n\
    ScriptType: v4.00+\nPlayResX: 640\nPlayResY: 360\nWrapStyle: 0\n\
    [V4+ Styles]\n\
    Format: Name,Fontname,Fontsize,PrimaryColour,SecondaryColour,OutlineColour,BackColour,Bold,Italic,Underline,StrikeOut,ScaleX,ScaleY,Spacing,Angle,BorderStyle,Outline,Shadow,Alignment,MarginL,MarginR,MarginV,Encoding\n";
const CAPTION_EVENTS: &str =
    "[Events]\nFormat: Layer,Start,End,Style,Name,MarginL,MarginR,MarginV,Effect,Text\n";

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ExportSettings {
    quality: Quality,
    canvas: Canvas,
    canvas_layout: VideoCanvas,
    burn_subtitles: bool,
}

impl Default for ExportSettings {
    fn default() -> Self {
        Self {
            quality: Quality::Standard,
            canvas: Canvas::Source,
            canvas_layout: VideoCanvas::default(),
            burn_subtitles: true,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Quality {
    #[default]
    Standard,
    High,
    Compact,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Canvas {
    #[default]
    Source,
    Landscape,
    Portrait,
}

impl ExportSettings {
    pub fn from_selection(quality: i32, canvas: i32) -> Result<Self> {
        let quality = match quality {
            0 => Quality::Standard,
            1 => Quality::High,
            2 => Quality::Compact,
            _ => bail!("書き出し画質を選択してください"),
        };
        let (canvas, aspect) = match canvas {
            0 => (Canvas::Source, CanvasAspect::Source),
            1 => (Canvas::Landscape, CanvasAspect::Landscape16x9),
            2 => (Canvas::Portrait, CanvasAspect::Portrait9x16),
            _ => bail!("書き出しの縦横比を選択してください"),
        };
        let canvas_layout = VideoCanvas {
            aspect_ratio: aspect,
            ..VideoCanvas::default()
        };
        Ok(Self {
            quality,
            canvas,
            canvas_layout,
            burn_subtitles: true,
        })
    }

    pub fn from_v3(
        preset: &str,
        aspect_override: Option<CanvasAspect>,
        burn_subtitles: bool,
        project_canvas: VideoCanvas,
    ) -> Result<Self> {
        let quality = match preset {
            "standard" => Quality::Standard,
            "high" => Quality::High,
            "compact" => Quality::Compact,
            other => bail!("未対応の書き出しプリセットです: {other} (standard / high / compact)"),
        };
        let mut canvas_layout = project_canvas;
        if let Some(aspect) = aspect_override
            && aspect != CanvasAspect::Source
        {
            canvas_layout.aspect_ratio = aspect;
        }
        canvas_layout.validate()?;
        let canvas = match canvas_layout.aspect_ratio {
            CanvasAspect::Source => Canvas::Source,
            CanvasAspect::Landscape16x9 => Canvas::Landscape,
            CanvasAspect::Portrait9x16 => Canvas::Portrait,
        };
        Ok(Self {
            quality,
            canvas,
            canvas_layout,
            burn_subtitles,
        })
    }

    pub fn preset_str(self) -> &'static str {
        match self.quality {
            Quality::Standard => "standard",
            Quality::High => "high",
            Quality::Compact => "compact",
        }
    }

    pub fn aspect_ratio(self) -> CanvasAspect {
        self.canvas_layout.aspect_ratio
    }

    pub fn canvas_layout(self) -> VideoCanvas {
        self.canvas_layout
    }

    pub fn burn_subtitles(self) -> bool {
        self.burn_subtitles
    }

    pub fn crf(self) -> &'static str {
        match self.quality {
            Quality::Standard => "20",
            Quality::High => "18",
            Quality::Compact => "26",
        }
    }

    pub fn video_filter(self) -> String {
        if self.canvas_layout.fit_mode == CanvasFitMode::Contain
            && self.canvas_layout.background_color == [0, 0, 0]
        {
            let (width, height) = match self.canvas {
                Canvas::Source => return "pad=ceil(iw/2)*2:ceil(ih/2)*2".to_owned(),
                Canvas::Landscape => (1280, 720),
                Canvas::Portrait => (720, 1280),
            };
            // Fit the source's display aspect ratio, including non-square source pixels.
            // Round down to even dimensions for YUV 4:2:0, then pad to fill the canvas.
            return format!(
                "scale=w='max(2,trunc(min({width},{height}*dar)/2)*2)':\
                 h='max(2,trunc(min({height},{width}/dar)/2)*2)',\
                 setsar=1,pad={width}:{height}:(ow-iw)/2:(oh-ih)/2"
            );
        }
        self.canvas_layout.video_filter()
    }
}

#[derive(Clone)]
pub struct ExportSnapshot {
    video: PathBuf,
    stream: usize,
    seek_us: i64,
    range: ClipRange,
    timeline_duration_us: i64,
    audio: Vec<Track>,
    muted_audio_tracks: BTreeSet<String>,
    video_clips: Vec<VideoClip>,
    audio_clips: Vec<AudioClip>,
    processing_graph: ProcessingGraph,
    captions: Vec<Caption>,
    ass_script: Option<String>,
    settings: ExportSettings,
}

impl ExportSnapshot {
    pub fn timeline_duration_us(&self) -> i64 {
        self.timeline_duration_us
    }

    pub fn captions(&self) -> &[Caption] {
        &self.captions
    }

    pub fn settings(&self) -> ExportSettings {
        self.settings
    }

    pub fn capture(
        project: &Project,
        duration: i64,
        stream: usize,
        origin_us: i64,
        settings: ExportSettings,
    ) -> Self {
        let range = project.playback_range(duration);
        let video_clips = project.effective_video_clips(duration);
        let timeline_duration_us = project.timeline_duration_us(duration);
        let has_explicit_v3_clips = !project.video_clips.is_empty();
        let (caption_start, caption_end) =
            if has_explicit_v3_clips && !project.captions_use_source_time {
                (0, timeline_duration_us)
            } else {
                let start = project.caption_time_offset(range);
                (start, start + range.duration())
            };
        let captions: Vec<Caption> = project
            .captions
            .iter()
            .filter(|caption| caption.start_us < caption_end && caption.end_us > caption_start)
            .cloned()
            .map(|mut caption| {
                caption.start_us = caption.start_us.max(caption_start) - caption_start;
                caption.end_us = caption.end_us.min(caption_end) - caption_start;
                caption
            })
            .collect();
        let ass_script = if settings.burn_subtitles && !captions.is_empty() {
            caption_script_for_project(project, &captions, timeline_duration_us).ok()
        } else {
            None
        };
        Self {
            video: project.video.clone(),
            stream,
            seek_us: origin_us.saturating_add(range.source_start_us),
            range,
            timeline_duration_us,
            audio: project.audio.clone(),
            muted_audio_tracks: project.muted_audio_tracks.clone(),
            video_clips,
            audio_clips: project.audio_clips.clone(),
            processing_graph: project.processing_graph.clone(),
            captions,
            ass_script,
            settings,
        }
    }

    fn uses_v3_filter_pipeline(&self) -> bool {
        self.video_clips.len() > 1
            || !self.audio_clips.is_empty()
            || !self.processing_graph.is_empty()
            || self.video_clips.iter().any(|c| {
                (c.speed - 1.0).abs() >= 1e-9
                    || !c.transform.is_default()
                    || (!c.source.as_os_str().is_empty() && c.source != self.video)
            })
    }

    pub fn write(self, mut destination: PathBuf) -> Result<PathBuf> {
        if destination.extension().is_none() {
            destination.set_extension("mp4");
        }
        ensure!(
            destination
                .extension()
                .is_some_and(|ext| ext.eq_ignore_ascii_case("mp4")),
            "書き出し先には .mp4 を指定してください"
        );
        let destination = std::path::absolute(destination)?;
        ensure!(!destination.exists(), "既存のファイルは上書きしません");
        let parent = destination
            .parent()
            .context("書き出し先のフォルダーがありません")?;
        let workspace =
            tempfile::tempdir_in(parent).context("書き出し先に一時フォルダーを作成できません")?;
        let output = tempfile::NamedTempFile::new_in(workspace.path())?.into_temp_path();
        let log = workspace.path().join("ffmpeg.log");

        if self.uses_v3_filter_pipeline() {
            self.write_v3_pipeline(workspace.path(), output.file_name().unwrap(), &log)?;
            output
                .persist_noclobber(&destination)
                .context("書き出し先に新しいファイルを保存できません")?;
            return Ok(destination);
        }

        let video = std::path::absolute(&self.video)?;
        let active_audio: Vec<Track> = self
            .audio
            .into_iter()
            .filter(|t| !self.muted_audio_tracks.contains(&t.name))
            .collect();
        let mut command = Command::new(ffmpeg_on_path()?);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            // CREATE_NO_WINDOW keeps the console hidden while the GUI is active.
            command.creation_flags(0x0800_0000);
        }
        command
            .current_dir(workspace.path())
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-xerror",
                "-nostdin",
                "-y",
            ])
            .args([
                "-abort_on",
                "empty_output_stream",
                "-protocol_whitelist",
                "file",
            ])
            .args(["-seek_timestamp", "1", "-ss", &seconds(self.seek_us), "-i"])
            .arg(video)
            .stdout(Stdio::null())
            .stderr(File::create(&log)?);
        if active_audio.is_empty() {
            command.stdin(Stdio::null()).arg("-an");
        } else {
            command
                .stdin(Stdio::piped())
                .args(["-f", "s16le", "-ar", "48000", "-ac", "2", "-i", "pipe:0"])
                .args(["-map", "1:a:0", "-c:a", "aac", "-b:a", "192k"]);
        }
        let mut video_filter = self.settings.video_filter();
        if let Some(script) = &self.ass_script {
            fs::write(workspace.path().join("captions.ass"), script)?;
            // Subtitle path stays constant, including when the project path contains filter syntax.
            video_filter.push_str(",ass=filename=captions.ass");
        }
        command
            .args([
                "-map",
                &format!("0:{}", self.stream),
                "-vf",
                &video_filter,
                "-t",
            ])
            .arg(seconds(self.range.duration()))
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                self.settings.crf(),
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
            ])
            .arg(output.file_name().unwrap());

        let mut child = command
            .spawn()
            .context("書き出しには PATH 上の FFmpeg が必要です")?;
        let mix = if let Some(stdin) = child.stdin.take() {
            write_export_mix(active_audio, self.range, stdin)
        } else {
            Ok(())
        };
        // Always reap FFmpeg and remove the staged output on failure.
        let status = child.wait().context("FFmpeg の書き出し結果を待てません")?;
        if let Err(error) = mix {
            let closed = error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::BrokenPipe);
            if !closed || status.success() {
                return Err(error.context("書き出し用音声を読み込めません"));
            }
        }
        if !status.success() {
            let reason = fs::read_to_string(&log).unwrap_or_default();
            let first_error = reason.lines().find(|line| !line.is_empty()).unwrap_or("");
            bail!("FFmpeg で書き出せませんでした ({status}) {first_error}");
        }
        output
            .persist_noclobber(&destination)
            .context("書き出し先に新しいファイルを保存できません")?;
        Ok(destination)
    }

    fn write_v3_pipeline(
        self,
        workspace: &std::path::Path,
        output_file: &std::ffi::OsStr,
        log: &std::path::Path,
    ) -> Result<()> {
        ensure!(
            !self.video_clips.is_empty(),
            "書き出す映像クリップがありません"
        );
        let mut command = Command::new(ffmpeg_on_path()?);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        command
            .current_dir(workspace)
            .args(["-hide_banner", "-loglevel", "error", "-nostdin", "-y"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(File::create(log)?);

        let mut input_idx = 0usize;
        let mut filter_parts = Vec::new();
        let canvas_vf = self.settings.video_filter();

        // 1. Video clip chain
        let mut video_labels = Vec::with_capacity(self.video_clips.len());
        for (ci, clip) in self.video_clips.iter().enumerate() {
            let src_path = if clip.source.as_os_str().is_empty() {
                std::path::absolute(&self.video)?
            } else {
                std::path::absolute(&clip.source)?
            };
            command
                .args([
                    "-ss",
                    &seconds(clip.source_start_us),
                    "-t",
                    &seconds(clip.source_duration_us()),
                    "-i",
                ])
                .arg(src_path);

            let mut chain = format!("[{input_idx}:v]");
            let mut filters = Vec::new();
            if !clip.transform.is_default() {
                let t = clip.transform;
                if (t.crop_w - 1.0).abs() > 1e-6
                    || (t.crop_h - 1.0).abs() > 1e-6
                    || t.crop_x.abs() > 1e-6
                    || t.crop_y.abs() > 1e-6
                {
                    filters.push(format!(
                        "crop=iw*{:.4}:ih*{:.4}:iw*{:.4}:ih*{:.4}",
                        t.crop_w, t.crop_h, t.crop_x, t.crop_y
                    ));
                }
            }
            if (clip.speed - 1.0).abs() >= 1e-9 {
                filters.push(format!("setpts=(PTS-STARTPTS)/{:.6}", clip.speed));
            } else {
                filters.push("setpts=PTS-STARTPTS".to_owned());
            }
            filters.push(canvas_vf.clone());
            filters.push("fps=30".to_owned());
            for node in self
                .processing_graph
                .ordered_nodes_for(GraphNodeKind::Video, Some(&clip.track_id))
            {
                filters.push(node.to_ffmpeg_filter()?);
            }
            for node in self
                .processing_graph
                .ordered_nodes_for(GraphNodeKind::Video, None)
            {
                filters.push(node.to_ffmpeg_filter()?);
            }
            chain.push_str(&filters.join(","));
            let label = format!("vc{ci}");
            chain.push_str(&format!("[{label}]"));
            filter_parts.push(chain);
            video_labels.push(format!("[{label}]"));
            input_idx += 1;
        }

        if video_labels.len() == 1 {
            filter_parts.push(format!("{}null[vcat]", video_labels[0]));
        } else {
            filter_parts.push(format!(
                "{}concat=n={}:v=1:a=0[vcat]",
                video_labels.concat(),
                video_labels.len()
            ));
        }

        if let Some(script) = &self.ass_script {
            fs::write(workspace.join("captions.ass"), script)?;
            filter_parts.push("[vcat]ass=filename=captions.ass[vout]".to_owned());
        } else {
            filter_parts.push("[vcat]null[vout]".to_owned());
        }

        // 2. Audio track chain across all timeline video clips (respecting mutes, gains, speed, graph nodes)
        let active_tracks: Vec<&Track> = self
            .audio
            .iter()
            .filter(|t| !self.muted_audio_tracks.contains(&t.name))
            .collect();
        let has_audio = !active_tracks.is_empty();
        if has_audio {
            let mut track_labels = Vec::with_capacity(active_tracks.len());
            for (ti, track) in active_tracks.iter().enumerate() {
                let track_path = std::path::absolute(&track.path)?;
                let mut seg_labels = Vec::with_capacity(self.video_clips.len());
                for (ci, clip) in self.video_clips.iter().enumerate() {
                    let seg_label = format!("at{ti}c{ci}");
                    let dur_us = clip.timeline_duration_us();
                    let dur_s = seconds(dur_us);
                    let src_dur_us = clip.source_duration_us();
                    let file_start_us = (clip.source_start_us - track.offset_us).max(0);
                    let pad_lead_us = (track.offset_us - clip.source_start_us).max(0);
                    let read_len_us = (src_dur_us - pad_lead_us).max(0);
                    if read_len_us == 0 || track.gain == 0.0 {
                        filter_parts.push(format!(
                            "aevalsrc=0:c=stereo:s=48000:d={dur_s}[{seg_label}]"
                        ));
                    } else {
                        command
                            .args([
                                "-ss",
                                &seconds(file_start_us),
                                "-t",
                                &seconds(read_len_us),
                                "-i",
                            ])
                            .arg(&track_path);
                        let mut chain = format!(
                            "[{input_idx}:a]aformat=sample_fmts=flt:sample_rates=48000:channel_layouts=stereo,\
                             volume={:.9}:precision=float",
                            track.gain
                        );
                        if pad_lead_us > 0 {
                            let delay_ms = (pad_lead_us + 500) / 1000;
                            chain.push_str(&format!(",adelay={delay_ms}:all=1"));
                        }
                        if (clip.speed - 1.0).abs() >= 1e-9 {
                            chain.push_str(&format!(",{}", atempo_chain(clip.speed)));
                        }
                        chain.push_str(&format!(
                            ",apad=whole_dur={dur_s},atrim=0:{dur_s},asetpts=PTS-STARTPTS[{seg_label}]"
                        ));
                        filter_parts.push(chain);
                        input_idx += 1;
                    }
                    seg_labels.push(format!("[{seg_label}]"));
                }

                let track_cat = format!("at{ti}_cat");
                if seg_labels.len() == 1 {
                    filter_parts.push(format!("{}anull[{track_cat}]", seg_labels[0]));
                } else {
                    filter_parts.push(format!(
                        "{}concat=n={}:v=0:a=1[{track_cat}]",
                        seg_labels.concat(),
                        seg_labels.len()
                    ));
                }

                let track_nodes = self
                    .processing_graph
                    .ordered_nodes_for(GraphNodeKind::Audio, Some(&track.name));
                let track_out = format!("at{ti}_out");
                if track_nodes.is_empty() {
                    filter_parts.push(format!("[{track_cat}]anull[{track_out}]"));
                } else {
                    let exprs = track_nodes
                        .iter()
                        .map(|n| n.to_ffmpeg_filter())
                        .collect::<Result<Vec<_>>>()?
                        .join(",");
                    filter_parts.push(format!("[{track_cat}]{exprs}[{track_out}]"));
                }
                track_labels.push(format!("[{track_out}]"));
            }

            if track_labels.len() == 1 {
                filter_parts.push(format!("{}anull[amixed]", track_labels[0]));
            } else {
                filter_parts.push(format!(
                    "{}amix=inputs={}:duration=first:dropout_transition=0:normalize=0[amixed]",
                    track_labels.concat(),
                    track_labels.len()
                ));
            }

            let mut mix_nodes = self
                .processing_graph
                .ordered_nodes_for(GraphNodeKind::Audio, Some("mix"));
            mix_nodes.extend(
                self.processing_graph
                    .ordered_nodes_for(GraphNodeKind::Audio, None),
            );
            if mix_nodes.is_empty() {
                filter_parts.push("[amixed]anull[aout]".to_owned());
            } else {
                let exprs = mix_nodes
                    .iter()
                    .map(|n| n.to_ffmpeg_filter())
                    .collect::<Result<Vec<_>>>()?
                    .join(",");
                filter_parts.push(format!("[amixed]{exprs}[aout]"));
            }
        }

        let graph = filter_parts.join(";");
        command.args(["-filter_complex", &graph, "-map", "[vout]"]);
        if has_audio {
            command.args(["-map", "[aout]", "-c:a", "aac", "-b:a", "192k"]);
        } else {
            command.arg("-an");
        }
        command
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "veryfast",
                "-crf",
                self.settings.crf(),
                "-pix_fmt",
                "yuv420p",
                "-movflags",
                "+faststart",
                "-f",
                "mp4",
            ])
            .arg(output_file);

        let status = command
            .status()
            .context("書き出しには PATH 上の FFmpeg が必要です")?;
        if !status.success() {
            let reason = fs::read_to_string(log).unwrap_or_default();
            let first_error = reason.lines().find(|line| !line.is_empty()).unwrap_or("");
            bail!("FFmpeg で書き出せませんでした ({status}) {first_error}");
        }
        Ok(())
    }
}

pub fn atempo_chain(speed: f64) -> String {
    let mut parts = Vec::new();
    let mut remaining = speed.clamp(0.25, 4.0);
    while remaining > 2.0 {
        parts.push("atempo=2.0".to_owned());
        remaining /= 2.0;
    }
    while remaining < 0.5 {
        parts.push("atempo=0.5".to_owned());
        remaining /= 0.5;
    }
    parts.push(format!("atempo={remaining:.6}"));
    parts.join(",")
}

pub fn ffmpeg_on_path() -> Result<PathBuf> {
    let program = format!("ffmpeg{}", std::env::consts::EXE_SUFFIX);
    std::env::var_os("PATH")
        .and_then(|path| {
            std::env::split_paths(&path)
                .filter(|dir| dir.is_absolute())
                .map(|dir| dir.join(&program))
                .find(|entry| entry.is_file())
        })
        .context("書き出しには PATH 上の FFmpeg が必要です")
}

fn seconds(micros: i64) -> String {
    let magnitude = micros.unsigned_abs();
    let sign = if micros < 0 { "-" } else { "" };
    format!(
        "{sign}{}.{:06}",
        magnitude / SECOND as u64,
        magnitude % SECOND as u64
    )
}

fn ass_time(micros: i64) -> String {
    let units = (micros + 9_999) / 10_000;
    let seconds = units / 100;
    format!(
        "{}:{:02}:{:02}.{:02}",
        seconds / 3600,
        seconds / 60 % 60,
        seconds % 60,
        units % 100
    )
}

fn ass_color([red, green, blue]: [u8; 3]) -> String {
    format!("&H00{blue:02X}{green:02X}{red:02X}")
}

fn ass_color_with_alpha([red, green, blue]: [u8; 3], opacity: u8) -> String {
    // ASS alpha is inverted: 0x00 = opaque, 0xFF = transparent.
    let ass_alpha = 255u8.saturating_sub(opacity);
    format!("&H{ass_alpha:02X}{blue:02X}{green:02X}{red:02X}")
}

fn format_ass_style_line(name: &str, style: &ResolvedSubtitleStyle) -> String {
    let text_color = ass_color(style.text_color);
    if let Some(bg) = style.background {
        let box_color = ass_color_with_alpha(bg.color, bg.alpha);
        let pad = style.outline_width.max(4);
        format!(
            "Style: {name},{},{},{text_color},{text_color},{box_color},{box_color},0,0,0,0,100,100,0,0,3,{pad},0,{},16,16,20,1",
            style.font_family, style.font_size, style.alignment,
        )
    } else {
        let outline_color = ass_color(style.outline_color);
        format!(
            "Style: {name},{},{},{text_color},{text_color},{outline_color},&HFF000000,0,0,0,0,100,100,0,0,1,{},0,{},16,16,20,1",
            style.font_family, style.font_size, style.outline_width, style.alignment,
        )
    }
}

fn encode_ass_text(raw: &str) -> String {
    let text = raw.replace("\r\n", "\n").replace('\r', "\n");
    let mut encoded = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '\n' => encoded.push_str("\\N"),
            '\\' => encoded.push_str("\\\u{2060}"),
            '{' | '}' => {
                encoded.push('\\');
                encoded.push(ch);
            }
            '\t' => encoded.push(' '),
            ch if ch.is_control() => {}
            ch => encoded.push(ch),
        }
    }
    encoded
}

pub fn caption_script(
    captions: &[Caption],
    duration: i64,
    style: &SubtitleStyle,
) -> Result<String> {
    use std::fmt::Write as _;
    style.validate()?;
    let resolved = ResolvedSubtitleStyle::from(style);
    let mut script = CAPTION_HEADER.to_owned();
    let _ = writeln!(script, "{}", format_ass_style_line("Default", &resolved));
    script.push_str(CAPTION_EVENTS);
    for caption in captions {
        let end = caption.end_us.min(duration);
        if caption.text.is_empty() || caption.start_us >= end {
            continue;
        }
        let encoded = encode_ass_text(&caption.text);
        let _ = writeln!(
            script,
            "Dialogue: 0,{},{},Default,,0,0,0,,{encoded}",
            ass_time(caption.start_us),
            ass_time(end),
        );
    }
    Ok(script)
}

pub fn caption_script_for_project(
    project: &Project,
    captions: &[Caption],
    duration: i64,
) -> Result<String> {
    use std::fmt::Write as _;
    project.subtitle_style.validate()?;
    let mut styles: Vec<(String, ResolvedSubtitleStyle)> = Vec::new();
    let mut default_resolved = ResolvedSubtitleStyle::from(&project.subtitle_style);
    default_resolved.apply_patch(&project.project_subtitle_style_patch);
    default_resolved.validate()?;
    styles.push(("Default".to_owned(), default_resolved));

    let mut per_caption_style: Vec<String> = Vec::with_capacity(captions.len());
    for caption in captions {
        let resolved = project.resolve_caption_style(caption);
        resolved.validate()?;
        if let Some((name, _)) = styles.iter().find(|(_, existing)| *existing == resolved) {
            per_caption_style.push(name.clone());
        } else {
            let name = format!("Scoped_{}", styles.len());
            styles.push((name.clone(), resolved));
            per_caption_style.push(name);
        }
    }

    let mut script = CAPTION_HEADER.to_owned();
    for (name, style) in &styles {
        let _ = writeln!(script, "{}", format_ass_style_line(name, style));
    }
    script.push_str(CAPTION_EVENTS);
    for (caption, style_name) in captions.iter().zip(&per_caption_style) {
        let end = caption.end_us.min(duration);
        if caption.text.is_empty() || caption.start_us >= end {
            continue;
        }
        let encoded = encode_ass_text(&caption.text);
        let _ = writeln!(
            script,
            "Dialogue: 0,{},{},{style_name},,0,0,0,,{encoded}",
            ass_time(caption.start_us),
            ass_time(end),
        );
    }
    Ok(script)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::subtitle_style::{SubtitleBackground, SubtitleStylePatch};

    #[test]
    fn caption_script_keeps_plain_text_and_clips_to_timeline_end() -> Result<()> {
        let cue = Caption {
            id: "one".into(),
            start_us: 100_000,
            end_us: 3_000_000,
            speaker: "話者A".into(),
            text: "A: first\r\n{\\pos(1,1)}".into(),
        };
        let empty = Caption {
            id: "empty".into(),
            speaker: "話者B".into(),
            text: String::new(),
            ..cue.clone()
        };
        let script = caption_script(&[cue, empty], 2_000_000, &SubtitleStyle::default())?;
        assert!(script.contains("0:00:00.10,0:00:02.00"));
        assert!(script.contains(",,A: first\\N\\{\\\u{2060}pos(1,1)\\}"));
        assert!(!script.contains("話者"));
        assert_eq!(script.matches("Dialogue:").count(), 1);
        Ok(())
    }

    #[test]
    fn caption_script_uses_opaque_bgr_glyph_colors_without_a_box() -> Result<()> {
        let mut style = SubtitleStyle {
            font_family: "Yu Gothic UI".into(),
            font_size: 40,
            text_color: [0x12, 0x34, 0x56],
            outline_color: [0xAB, 0xCD, 0xEF],
            outline_width: 0,
        };
        let script = caption_script(&[], 1_000_000, &style)?;
        assert!(script.contains(
            "Style: Default,Yu Gothic UI,40,&H00563412,&H00563412,&H00EFCDAB,&HFF000000,0,0,0,0,100,100,0,0,1,0,0,2,16,16,20,1\n"
        ));
        style.font_family = "Bad,Font".into();
        assert!(caption_script(&[], 1_000_000, &style).is_err());
        Ok(())
    }

    #[test]
    fn caption_script_for_project_emits_scoped_speaker_and_background_styles() -> Result<()> {
        let mut project = Project::new("fixture.mp4".into(), vec![])?;
        project.speaker_subtitle_styles.insert(
            "話者A".into(),
            SubtitleStylePatch {
                text_color: Some([255, 255, 0]),
                background: Some(SubtitleBackground {
                    color: [0, 0, 0],
                    alpha: 192,
                }),
                ..Default::default()
            },
        );
        let cues = vec![
            Caption {
                id: "s1".into(),
                start_us: 0,
                end_us: 1_000_000,
                speaker: "話者A".into(),
                text: "黄色字幕".into(),
            },
            Caption {
                id: "s2".into(),
                start_us: 1_000_000,
                end_us: 2_000_000,
                speaker: "話者B".into(),
                text: "既定字幕".into(),
            },
        ];
        let script = caption_script_for_project(&project, &cues, 2_000_000)?;
        assert!(script.contains("Style: Scoped_1,Arial,24,&H0000FFFF,&H0000FFFF,&H3F000000,&H3F000000,0,0,0,0,100,100,0,0,3,4,0,2"));
        assert!(script.contains(",Scoped_1,,0,0,0,,黄色字幕"));
        assert!(script.contains(",Default,,0,0,0,,既定字幕"));
        Ok(())
    }

    #[test]
    fn source_captions_are_trimmed_and_shifted_to_the_clip_timeline() -> Result<()> {
        let mut project = Project::new("fixture.mp4".into(), vec![])?;
        project.set_clip(
            ClipRange {
                source_start_us: 1_000_000,
                source_end_us: 3_000_000,
            },
            4_000_000,
        )?;
        project.captions_use_source_time = true;
        for (text, start_us, end_us) in [
            ("before", 500_000, 1_000_000),
            ("left", 800_000, 1_200_000),
            ("inside", 1_200_000, 2_000_000),
            ("right", 2_800_000, 3_200_000),
            ("after", 3_000_000, 3_400_000),
        ] {
            project.captions.push(Caption {
                id: text.into(),
                start_us,
                end_us,
                speaker: String::new(),
                text: text.into(),
            });
        }
        let snapshot =
            ExportSnapshot::capture(&project, 4_000_000, 0, 0, ExportSettings::default());
        assert_eq!(
            snapshot
                .captions
                .iter()
                .map(|cue| (cue.text.as_str(), cue.start_us, cue.end_us))
                .collect::<Vec<_>>(),
            [
                ("left", 0, 200_000),
                ("inside", 200_000, 1_000_000),
                ("right", 1_800_000, 2_000_000),
            ],
        );
        Ok(())
    }

    #[test]
    fn export_settings_validate_selections_and_preserve_the_default() {
        let standard = ExportSettings::from_selection(0, 0).unwrap();
        assert_eq!(standard.crf(), "20");
        assert_eq!(standard.video_filter(), "pad=ceil(iw/2)*2:ceil(ih/2)*2");
        assert_eq!(ExportSettings::from_selection(2, 1).unwrap().crf(), "26");
        assert!(ExportSettings::from_selection(3, 0).is_err());
        assert!(ExportSettings::from_selection(0, -1).is_err());
    }
}
