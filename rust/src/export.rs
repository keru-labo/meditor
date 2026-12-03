use crate::ExportSelection;
use meditor_playback::ai::{ExportCanvas, ExportPreferences, ExportQuality};
pub(crate) use meditor_playback::export::{ExportSettings, ExportSnapshot};

impl From<ExportPreferences> for ExportSelection {
    fn from(preferences: ExportPreferences) -> Self {
        Self {
            quality: match preferences.quality {
                None | Some(ExportQuality::Standard) => 0,
                Some(ExportQuality::High) => 1,
                Some(ExportQuality::Compact) => 2,
            },
            canvas: match preferences.canvas {
                None | Some(ExportCanvas::Source) => 0,
                Some(ExportCanvas::Landscape) => 1,
                Some(ExportCanvas::Portrait) => 2,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::{Result, ensure};
    use meditor_playback::{
        export::ffmpeg_on_path,
        project::{Caption, ClipRange, Project, Track},
        subtitle_style::SubtitleStyle,
    };
    use std::{
        fs::{self, File},
        io::Write,
        path::Path,
        process::Command,
    };

    fn ffmpeg(args: &[&str], path: &Path) -> Result<Vec<u8>> {
        let output = Command::new(ffmpeg_on_path()?)
            .args(["-hide_banner", "-loglevel", "error", "-nostdin"])
            .args(args)
            .arg(path)
            .output()?;
        ensure!(
            output.status.success(),
            "FFmpeg fixture failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        Ok(output.stdout)
    }

    #[test]
    fn mp4_burns_the_captured_text_and_outline_colors() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("subtitle-style.mp4");
        ffmpeg(
            &[
                "-f",
                "lavfi",
                "-i",
                "color=0x238B45:size=320x180:rate=5:duration=0.4",
                "-c:v",
                "libx264",
            ],
            &source,
        )?;
        let mut project = Project::new(source, vec![])?;
        project.captions.push(Caption {
            id: "title".into(),
            start_us: 0,
            end_us: 400_000,
            speaker: String::new(),
            text: "STYLE".into(),
        });
        project.subtitle_style = SubtitleStyle {
            font_size: 72,
            text_color: [255, 240, 0],
            outline_color: [255, 0, 255],
            outline_width: 12,
            ..SubtitleStyle::default()
        };
        let snapshot = ExportSnapshot::capture(&project, 400_000, 0, 0, ExportSettings::default());
        project.subtitle_style = SubtitleStyle::default();
        let output = snapshot.write(directory.path().join("styled.mp4"))?;

        let pixels = ffmpeg(
            &[
                "-i",
                output.to_str().unwrap(),
                "-frames:v",
                "1",
                "-pix_fmt",
                "rgb24",
                "-f",
                "rawvideo",
                "-threads",
                "1",
            ],
            Path::new("pipe:1"),
        )?;
        assert_eq!(pixels.len(), 320 * 180 * 3);
        let (pixels, _) = pixels.as_chunks::<3>();
        assert!(
            pixels
                .iter()
                .any(|&[red, green, blue]| red > 170 && green > 150 && blue < 90),
            "expected yellow glyphs in the decoded frame"
        );
        assert!(
            pixels
                .iter()
                .any(|&[red, green, blue]| red > 170 && green < 90 && blue > 160),
            "expected a magenta outline in the decoded frame"
        );
        Ok(())
    }

    #[test]
    fn mp4_contains_burned_in_captions_and_the_offset_wav_mix() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("元動画 (1).mp4");
        ffmpeg(
            &[
                "-f",
                "lavfi",
                "-i",
                "color=black:size=192x108:rate=10:duration=3",
                "-vf",
                "drawbox=x=0:y=0:w=48:h=32:color=white:t=fill:enable='lt(t,0.5)+gte(t,2.5)'",
                "-c:v",
                "libx264",
            ],
            &source,
        )?;
        let wav = directory.path().join("話者.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav, spec)?;
        for frame in 0..96_000 {
            let sample = ((frame as f32 * std::f32::consts::TAU / 100.0).sin() * 7_000.0) as i16;
            writer.write_sample(sample)?;
            writer.write_sample(sample)?;
        }
        writer.finalize()?;
        let mut project = Project::new(
            source,
            vec![Track {
                path: wav,
                name: "話者A".into(),
                offset_us: 900_000,
                gain: 0.5,
            }],
        )?;
        project.set_clip(
            ClipRange {
                source_start_us: 500_000,
                source_end_us: 2_500_000,
            },
            3_000_000,
        )?;
        project.captions.push(Caption {
            id: "one".into(),
            start_us: 200_000,
            end_us: 900_000,
            speaker: "話者A".into(),
            text: "{\\an9}実況\nSecond line".into(),
        });
        let snapshot =
            ExportSnapshot::capture(&project, 3_000_000, 0, 0, ExportSettings::default());
        project.captions.clear();
        project.audio.clear();
        let output = snapshot.write(directory.path().join("書き出し '日本語'.mp4"))?;
        let frame = |time| -> Result<Vec<u8>> {
            let pixels = ffmpeg(
                &[
                    "-ss",
                    time,
                    "-sn",
                    "-i",
                    output.to_str().unwrap(),
                    "-frames:v",
                    "1",
                    "-f",
                    "rawvideo",
                    "-pix_fmt",
                    "gray",
                    "-threads",
                    "1",
                ],
                Path::new("pipe:1"),
            )?;
            assert_eq!(pixels.len(), 192 * 108);
            Ok(pixels)
        };
        let burned = frame("0.4")?;
        let (top, bottom) = burned.split_at(192 * 54);
        // Caption text must appear without an enabled subtitle track or injected top alignment.
        assert!(top.iter().all(|&pixel| pixel < 10));
        assert!(bottom.iter().any(|&pixel| pixel > 80));
        assert!(frame("0.1")?.iter().all(|&pixel| pixel < 10));
        assert!(frame("0.9")?.iter().all(|&pixel| pixel < 10));
        assert!(frame("1.9")?.iter().all(|&pixel| pixel < 10));
        let audio = ffmpeg(
            &[
                "-i",
                output.to_str().unwrap(),
                "-map",
                "0:a:0",
                "-f",
                "s16le",
            ],
            Path::new("pipe:1"),
        )?;
        assert!(audio.len() >= 2 * 48_000 * 2 * 2);
        let peak = |start: usize, end: usize| {
            audio[start * 4..end * 4]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| i16::from_le_bytes(pair).unsigned_abs())
                .max()
                .unwrap_or_default()
        };
        assert!(peak(4_800, 9_600) < 100, "sound before the offset");
        assert!(peak(38_400, 43_200) > 1_500, "expected shifted sound");

        let existing = directory.path().join("keep.mp4");
        let mut file = File::create(&existing)?;
        file.write_all(b"keep this file")?;
        drop(file);
        let error = ExportSnapshot::capture(&project, 3_000_000, 0, 0, ExportSettings::default())
            .write(existing.clone())
            .unwrap_err();
        assert!(error.to_string().contains("上書き"));
        assert_eq!(fs::read(existing)?, b"keep this file");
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

    #[test]
    fn ai_proposal_prefills_the_same_choices_used_for_export() -> Result<()> {
        let proposed = ExportSelection::from(ExportPreferences {
            quality: Some(ExportQuality::High),
            canvas: Some(ExportCanvas::Portrait),
        });
        let settings = ExportSettings::from_selection(proposed.quality, proposed.canvas)?;
        assert_eq!(settings.crf(), "18");
        assert!(settings.video_filter().contains("pad=720:1280:"));

        let proposed = ExportSelection::from(ExportPreferences {
            quality: None,
            canvas: None,
        });
        let settings = ExportSettings::from_selection(proposed.quality, proposed.canvas)?;
        assert_eq!(settings.crf(), "20");
        assert_eq!(
            settings.video_filter(),
            ExportSettings::default().video_filter()
        );
        Ok(())
    }

    #[test]
    fn portrait_export_keeps_display_aspect_and_applies_chosen_quality() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let source = directory.path().join("anamorphic.mp4");
        ffmpeg(
            &[
                "-f",
                "lavfi",
                "-i",
                "color=white:size=96x64:rate=5:duration=0.4",
                "-vf",
                "setsar=3/2",
                "-c:v",
                "libx264",
            ],
            &source,
        )?;
        let project = Project::new(source, Vec::new())?;
        let settings = ExportSettings::from_selection(1, 2)?;
        let output = ExportSnapshot::capture(&project, 400_000, 0, 0, settings)
            .write(directory.path().join("portrait.mp4"))?;

        ffmpeg_next::init()?;
        let input = ffmpeg_next::format::input(&output)?;
        let stream = input
            .streams()
            .best(ffmpeg_next::media::Type::Video)
            .unwrap();
        let decoder = ffmpeg_next::codec::context::Context::from_parameters(stream.parameters())?
            .decoder()
            .video()?;
        assert_eq!((decoder.width(), decoder.height()), (720, 1280));

        let output_path = output.to_str().unwrap();
        let pixels = ffmpeg(
            &[
                "-i",
                output_path,
                "-frames:v",
                "1",
                "-pix_fmt",
                "gray",
                "-f",
                "rawvideo",
                "-threads",
                "1",
            ],
            Path::new("pipe:1"),
        )?;
        assert_eq!(pixels.len(), 720 * 1280);
        assert!(
            pixels[430 * 720 + 360] < 10,
            "anamorphic image should fit inside the black bars"
        );
        assert!(
            pixels[500 * 720 + 360] > 200,
            "fitted image must be visible"
        );

        let encoded = ffmpeg(
            &[
                "-i",
                output_path,
                "-map",
                "0:v:0",
                "-c:v",
                "copy",
                "-f",
                "h264",
            ],
            Path::new("pipe:1"),
        )?;
        assert!(String::from_utf8_lossy(&encoded).contains("crf=18.0"));
        Ok(())
    }
}
