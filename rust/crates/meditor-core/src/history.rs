//! Reversible caption, subtitle style and clip edits.

use crate::{
    project::{ClipRange, MAX_DURATION, Project},
    subtitle_style::SubtitleStyle,
};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use std::{collections::HashMap, mem};

const ARCHIVE_VERSION: u32 = 1;
const MAX_SAVED_EDITS_PER_STACK: usize = 128;
const MAX_SAVED_STACK_BYTES: usize = 512 * 1024;
const MAX_ARCHIVE_BYTES: usize = 2 * MAX_SAVED_STACK_BYTES + 64;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    content = "value",
    rename_all = "snake_case",
    deny_unknown_fields
)]
pub enum Edit {
    Caption {
        row: usize,
        id: String,
        speaker: String,
        text: String,
    },
    CaptionTiming {
        row: usize,
        id: String,
        start_us: i64,
        end_us: i64,
    },
    Clip(Option<ClipRange>),
    ClipWithCaptionBasis {
        #[serde(deserialize_with = "Option::deserialize")]
        range: Option<ClipRange>,
        captions_use_source_time: bool,
    },
    SubtitleStyle(SubtitleStyle),
    AudioTrackGain {
        track_index: usize,
        track_name: String,
        gain: f64,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditTarget {
    Caption(usize),
    Clip,
    SubtitleStyle,
    AudioTrack(usize),
}

impl Edit {
    // The same operation can be replayed in both directions because it retains
    // the previous value after each application.
    pub(crate) fn exchange(
        &mut self,
        project: &mut Project,
        duration: i64,
    ) -> Result<Option<EditTarget>> {
        match self {
            Self::Caption {
                row,
                id,
                speaker,
                text,
            } => {
                let caption = project
                    .captions
                    .get_mut(*row)
                    .filter(|caption| caption.id == *id)
                    .context("対象の字幕が見つかりません")?;
                if caption.speaker == *speaker && caption.text == *text {
                    return Ok(None);
                }
                mem::swap(&mut caption.speaker, speaker);
                mem::swap(&mut caption.text, text);
                Ok(Some(EditTarget::Caption(*row)))
            }
            Self::CaptionTiming {
                row,
                id,
                start_us,
                end_us,
            } => {
                ensure!(
                    *start_us >= 0 && *start_us < *end_us && *end_us <= MAX_DURATION,
                    "有効な字幕の開始・終了時刻を指定してください"
                );
                let caption = project
                    .captions
                    .get_mut(*row)
                    .filter(|caption| caption.id == *id)
                    .context("対象の字幕が見つかりません")?;
                if caption.start_us == *start_us && caption.end_us == *end_us {
                    return Ok(None);
                }
                mem::swap(&mut caption.start_us, start_us);
                mem::swap(&mut caption.end_us, end_us);
                Ok(Some(EditTarget::Caption(*row)))
            }
            Self::Clip(range) => {
                if project.clip == *range {
                    return Ok(None);
                }
                let previous = project.clip;
                project.set_clip_override(*range, duration)?;
                *range = previous;
                Ok(Some(EditTarget::Clip))
            }
            Self::ClipWithCaptionBasis {
                range,
                captions_use_source_time,
            } => {
                if project.clip == *range
                    && project.captions_use_source_time == *captions_use_source_time
                {
                    return Ok(None);
                }
                let previous = project.clip;
                project.set_clip_override(*range, duration)?;
                *range = previous;
                mem::swap(
                    &mut project.captions_use_source_time,
                    captions_use_source_time,
                );
                Ok(Some(EditTarget::Clip))
            }
            Self::SubtitleStyle(style) => {
                style.validate()?;
                if project.subtitle_style == *style {
                    return Ok(None);
                }
                mem::swap(&mut project.subtitle_style, style);
                Ok(Some(EditTarget::SubtitleStyle))
            }
            Self::AudioTrackGain {
                track_index,
                track_name,
                gain,
            } => {
                ensure!(
                    gain.is_finite() && (0.0..=4.0).contains(gain),
                    "音声トラックのゲインは 0.0〜4.0 の範囲で指定してください"
                );
                let track = project
                    .audio
                    .get_mut(*track_index)
                    .filter(|track| track.name == *track_name)
                    .context("対象の音声トラックが見つかりません")?;
                if track.gain.to_bits() == gain.to_bits() {
                    return Ok(None);
                }
                mem::swap(&mut track.gain, gain);
                Ok(Some(EditTarget::AudioTrack(*track_index)))
            }
        }
    }
}

#[derive(Default)]
pub struct EditHistory {
    undo: Vec<Edit>,
    redo: Vec<Edit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct StoredHistory {
    version: u32,
    undo: Vec<Edit>,
    redo: Vec<Edit>,
}

#[derive(Serialize)]
struct HistoryArchive<'a> {
    version: u32,
    undo: &'a [Edit],
    redo: &'a [Edit],
}

impl EditHistory {
    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    pub(crate) fn archive(&self) -> Result<Option<Box<RawValue>>> {
        let undo = retained_edits(&self.undo)?;
        let redo = retained_edits(&self.redo)?;
        if undo.is_empty() && redo.is_empty() {
            return Ok(None);
        }
        Ok(Some(to_raw_value(&HistoryArchive {
            version: ARCHIVE_VERSION,
            undo,
            redo,
        })?))
    }

    pub(crate) fn restore(archive: &RawValue, project: &Project, duration: i64) -> Result<Self> {
        ensure!(
            archive.get().len() <= MAX_ARCHIVE_BYTES,
            "作業履歴が大きすぎます"
        );
        let history: StoredHistory =
            serde_json::from_str(archive.get()).context("作業履歴を読み込めません")?;
        ensure!(history.version == ARCHIVE_VERSION, "未対応の作業履歴です");
        validate_sequence(&history.undo, project, duration)?;
        validate_sequence(&history.redo, project, duration)?;
        Ok(Self {
            undo: history.undo,
            redo: history.redo,
        })
    }

    pub fn apply(
        &mut self,
        project: &mut Project,
        duration: i64,
        mut edit: Edit,
    ) -> Result<Option<EditTarget>> {
        let target = edit.exchange(project, duration)?;
        if target.is_some() {
            self.undo.push(edit);
            self.redo.clear();
        }
        Ok(target)
    }

    pub fn undo(&mut self, project: &mut Project, duration: i64) -> Result<Option<EditTarget>> {
        Self::replay(&mut self.undo, &mut self.redo, project, duration)
    }

    pub fn redo(&mut self, project: &mut Project, duration: i64) -> Result<Option<EditTarget>> {
        Self::replay(&mut self.redo, &mut self.undo, project, duration)
    }

    fn replay(
        from: &mut Vec<Edit>,
        to: &mut Vec<Edit>,
        project: &mut Project,
        duration: i64,
    ) -> Result<Option<EditTarget>> {
        let Some(edit) = from.last_mut() else {
            return Ok(None);
        };
        let target = edit.exchange(project, duration)?;
        ensure!(target.is_some(), "対象はすでに変更先の状態です");
        to.push(from.pop().expect("replaying a non-empty history"));
        Ok(target)
    }
}

fn retained_edits(edits: &[Edit]) -> Result<&[Edit]> {
    let mut start = edits.len();
    let mut remaining = MAX_SAVED_STACK_BYTES;
    for edit in edits.iter().rev().take(MAX_SAVED_EDITS_PER_STACK) {
        // Skip serialization if the raw text alone exceeds the byte budget.
        if let Edit::Caption {
            id, speaker, text, ..
        } = edit
            && id
                .len()
                .saturating_add(speaker.len())
                .saturating_add(text.len())
                >= remaining
        {
            break;
        }
        let encoded_size = serde_json::to_vec(edit)?.len() + 1; // Include a possible comma.
        if encoded_size > remaining {
            break;
        }
        remaining -= encoded_size;
        start -= 1;
    }
    Ok(&edits[start..])
}

fn validate_sequence(edits: &[Edit], project: &Project, duration: i64) -> Result<()> {
    ensure!(
        edits.len() <= MAX_SAVED_EDITS_PER_STACK,
        "作業履歴の件数が上限を超えました"
    );
    let mut clip = project.clip;
    let mut captions_use_source_time = project.captions_use_source_time;
    let mut subtitle_style = &project.subtitle_style;
    let mut captions = HashMap::new();
    let mut caption_timings = HashMap::new();
    let mut track_gains = HashMap::new();
    for edit in edits.iter().rev() {
        match edit {
            Edit::Caption {
                row,
                id,
                speaker,
                text,
            } => {
                let source = project
                    .captions
                    .get(*row)
                    .filter(|caption| caption.id == *id)
                    .context("作業履歴の対象字幕が見つかりません")?;
                let current = captions
                    .entry(*row)
                    .or_insert((&source.speaker, &source.text));
                let next = (speaker, text);
                ensure!(*current != next, "作業履歴の変更前後が同じです");
                *current = next;
            }
            Edit::CaptionTiming {
                row,
                id,
                start_us,
                end_us,
            } => {
                ensure!(
                    *start_us >= 0 && *start_us < *end_us && *end_us <= MAX_DURATION,
                    "作業履歴の字幕時刻が無効です"
                );
                let source = project
                    .captions
                    .get(*row)
                    .filter(|caption| caption.id == *id)
                    .context("作業履歴の対象字幕が見つかりません")?;
                let current = caption_timings
                    .entry(*row)
                    .or_insert((source.start_us, source.end_us));
                let next = (*start_us, *end_us);
                ensure!(*current != next, "作業履歴の字幕時刻が変更前と同じです");
                *current = next;
            }
            Edit::Clip(range) => {
                ensure!(
                    clip != *range && range.is_none_or(|range| range.valid_for(duration)),
                    "作業履歴の素材区間が無効です"
                );
                clip = *range;
            }
            Edit::ClipWithCaptionBasis {
                range,
                captions_use_source_time: next_basis,
            } => {
                ensure!(
                    (clip != *range || captions_use_source_time != *next_basis)
                        && range.is_none_or(|range| range.valid_for(duration)),
                    "作業履歴の素材区間または字幕時刻の基準が無効です"
                );
                clip = *range;
                captions_use_source_time = *next_basis;
            }
            Edit::SubtitleStyle(style) => {
                style.validate()?;
                ensure!(
                    subtitle_style != style,
                    "作業履歴の字幕スタイルが変更前と同じです"
                );
                subtitle_style = style;
            }
            Edit::AudioTrackGain {
                track_index,
                track_name,
                gain,
            } => {
                ensure!(
                    gain.is_finite() && (0.0..=4.0).contains(gain),
                    "作業履歴の音声トラックゲインが無効です"
                );
                let source = project
                    .audio
                    .get(*track_index)
                    .filter(|track| track.name == *track_name)
                    .context("作業履歴の対象音声トラックが見つかりません")?;
                let current = track_gains.entry(*track_index).or_insert(source.gain);
                ensure!(
                    current.to_bits() != gain.to_bits(),
                    "作業履歴の音声トラックゲインが変更前と同じです"
                );
                *current = *gain;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{Caption, SECOND, Track};

    #[test]
    fn caption_timing_and_track_gain_round_trip_through_history_archive() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project_path = dir.path().join("project.json");
        let mut project = Project::new(
            "clip.mp4".into(),
            vec![Track {
                path: "voice.wav".into(),
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )?;
        project.captions.push(Caption {
            id: "sub_1".into(),
            start_us: 1_000_000,
            end_us: 2_000_000,
            speaker: "話者A".into(),
            text: "テスト".into(),
        });

        let mut history = EditHistory::default();
        assert!(
            history
                .apply(
                    &mut project,
                    10 * SECOND,
                    Edit::AudioTrackGain {
                        track_index: 0,
                        track_name: "voice".into(),
                        gain: 5.0,
                    },
                )
                .is_err()
        );
        assert!(
            history
                .apply(
                    &mut project,
                    10 * SECOND,
                    Edit::CaptionTiming {
                        row: 0,
                        id: "sub_1".into(),
                        start_us: 2_500_000,
                        end_us: 2_000_000,
                    },
                )
                .is_err()
        );

        assert_eq!(
            history.apply(
                &mut project,
                10 * SECOND,
                Edit::CaptionTiming {
                    row: 0,
                    id: "sub_1".into(),
                    start_us: 1_250_000,
                    end_us: 2_250_000,
                },
            )?,
            Some(EditTarget::Caption(0))
        );
        assert_eq!(
            history.apply(
                &mut project,
                10 * SECOND,
                Edit::AudioTrackGain {
                    track_index: 0,
                    track_name: "voice".into(),
                    gain: 0.5,
                },
            )?,
            Some(EditTarget::AudioTrack(0))
        );

        project.save_with_history(&project_path, &history)?;
        let mut reloaded = Project::load(&project_path)?;
        let mut restored = reloaded.take_edit_history(10 * SECOND)?;
        assert_eq!(
            restored.undo(&mut reloaded, 10 * SECOND)?,
            Some(EditTarget::AudioTrack(0))
        );
        assert_eq!(reloaded.audio[0].gain, 1.0);
        assert_eq!(
            restored.undo(&mut reloaded, 10 * SECOND)?,
            Some(EditTarget::Caption(0))
        );
        assert_eq!(reloaded.captions[0].start_us, 1_000_000);
        assert_eq!(reloaded.captions[0].end_us, 2_000_000);
        Ok(())
    }
}
