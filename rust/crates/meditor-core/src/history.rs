//! Reversible caption, clip, audio, graph, canvas and subtitle style edits with dependency-aware rollback.

use crate::{
    project::{
        AudioClip, Caption, ClipRange, GraphConnection, GraphNode, MAX_DURATION, Project,
        VideoCanvas, VideoClip,
    },
    subtitle_style::{SubtitleStyle, SubtitleStylePatch},
};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use serde_json::value::{RawValue, to_raw_value};
use std::{
    collections::{BTreeSet, HashMap},
    mem,
};

const ARCHIVE_VERSION: u32 = 1;
const MAX_SAVED_EDITS_PER_STACK: usize = 128;
const MAX_SAVED_STACK_BYTES: usize = 512 * 1024;
const MAX_ARCHIVE_BYTES: usize = 2 * MAX_SAVED_STACK_BYTES + 64;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "scope", rename_all = "snake_case")]
pub enum SubtitleStyleScopeKey {
    Project,
    Speaker { speaker: String },
    Subtitle { subtitle_id: String },
}

impl SubtitleStyleScopeKey {
    pub fn dependency_key(&self) -> String {
        match self {
            Self::Project => "subtitle_style:project".to_owned(),
            Self::Speaker { speaker } => format!("subtitle_style:speaker:{speaker}"),
            Self::Subtitle { subtitle_id } => format!("subtitle_style:subtitle:{subtitle_id}"),
        }
    }
}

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
    AudioTrackOffset {
        track_index: usize,
        track_name: String,
        offset_us: i64,
    },
    AudioTrackMute {
        track_name: String,
        muted: bool,
    },
    VideoClipSlot {
        clip_id: String,
        clip: Option<VideoClip>,
    },
    AudioClipSlot {
        clip_id: String,
        clip: Option<AudioClip>,
    },
    CaptionSlot {
        caption_id: String,
        caption: Option<Caption>,
    },
    ScopedSubtitleStyle {
        scope: SubtitleStyleScopeKey,
        patch: Option<SubtitleStylePatch>,
    },
    GraphNodeSlot {
        node_id: String,
        node: Option<GraphNode>,
        #[serde(default)]
        detached_connections: Vec<GraphConnection>,
    },
    GraphConnectionSlot {
        connection: GraphConnection,
        present: bool,
    },
    VideoCanvas(VideoCanvas),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EditTarget {
    Caption(usize),
    Clip,
    SubtitleStyle,
    AudioTrack(usize),
    AudioTrackMute(String),
    VideoClip(String),
    AudioClip(String),
    CaptionSlot(String),
    ScopedSubtitleStyle(String),
    GraphNode(String),
    GraphConnection,
    VideoCanvas,
}

impl Edit {
    pub fn dependency_key(&self) -> String {
        match self {
            Self::Caption { id, .. }
            | Self::CaptionTiming { id, .. }
            | Self::CaptionSlot { caption_id: id, .. } => format!("subtitle:{id}"),
            Self::Clip(_) | Self::ClipWithCaptionBasis { .. } => "clip:primary".to_owned(),
            Self::SubtitleStyle(_) => "subtitle_style:project".to_owned(),
            Self::ScopedSubtitleStyle { scope, .. } => scope.dependency_key(),
            Self::AudioTrackGain { track_name, .. }
            | Self::AudioTrackOffset { track_name, .. }
            | Self::AudioTrackMute { track_name, .. } => format!("track:{track_name}"),
            Self::VideoClipSlot { clip_id, .. } => format!("clip:{clip_id}"),
            Self::AudioClipSlot { clip_id, .. } => format!("audio_clip:{clip_id}"),
            Self::GraphNodeSlot { node_id, .. } => format!("node:{node_id}"),
            Self::GraphConnectionSlot { connection, .. } => {
                format!(
                    "node_conn:{}->{}",
                    connection.from_node_id, connection.to_node_id
                )
            }
            Self::VideoCanvas(_) => "canvas".to_owned(),
        }
    }

    pub fn is_timeline_structural(&self) -> bool {
        matches!(
            self,
            Self::Clip(_) | Self::ClipWithCaptionBasis { .. } | Self::VideoClipSlot { .. }
        )
    }

    pub fn timeline_span(&self, project: &Project) -> Option<[i64; 2]> {
        match self {
            Self::Caption { id, .. } => project
                .captions
                .iter()
                .find(|c| c.id == *id)
                .map(|c| [c.start_us, c.end_us]),
            Self::CaptionTiming {
                start_us, end_us, ..
            } => Some([*start_us, *end_us]),
            Self::CaptionSlot {
                caption_id,
                caption,
            } => caption
                .as_ref()
                .map(|c| [c.start_us, c.end_us])
                .or_else(|| {
                    project
                        .captions
                        .iter()
                        .find(|c| c.id == *caption_id)
                        .map(|c| [c.start_us, c.end_us])
                }),
            Self::VideoClipSlot { clip_id, clip } => clip
                .as_ref()
                .map(|c| [c.timeline_start_us, c.timeline_end_us()])
                .or_else(|| {
                    project
                        .video_clips
                        .iter()
                        .find(|c| c.id == *clip_id)
                        .map(|c| [c.timeline_start_us, c.timeline_end_us()])
                }),
            Self::AudioClipSlot { clip_id, clip } => clip
                .as_ref()
                .map(|c| [c.timeline_start_us, c.timeline_end_us()])
                .or_else(|| {
                    project
                        .audio_clips
                        .iter()
                        .find(|c| c.id == *clip_id)
                        .map(|c| [c.timeline_start_us, c.timeline_end_us()])
                }),
            Self::Clip(Some(range))
            | Self::ClipWithCaptionBasis {
                range: Some(range), ..
            } => Some([0, range.duration()]),
            _ => None,
        }
    }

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
                project.edited_caption_ids.insert(id.clone());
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
                project.edited_caption_ids.insert(id.clone());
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
            Self::AudioTrackOffset {
                track_index,
                track_name,
                offset_us,
            } => {
                ensure!(
                    (-MAX_DURATION..=MAX_DURATION).contains(offset_us),
                    "音声トラックのオフセットが範囲外です"
                );
                let track = project
                    .audio
                    .get_mut(*track_index)
                    .filter(|track| track.name == *track_name)
                    .context("対象の音声トラックが見つかりません")?;
                if track.offset_us == *offset_us {
                    return Ok(None);
                }
                mem::swap(&mut track.offset_us, offset_us);
                Ok(Some(EditTarget::AudioTrack(*track_index)))
            }
            Self::AudioTrackMute { track_name, muted } => {
                ensure!(
                    project.audio.iter().any(|t| t.name == *track_name),
                    "対象の音声トラックが見つかりません: {track_name}"
                );
                let current = project.muted_audio_tracks.contains(track_name);
                if current == *muted {
                    return Ok(None);
                }
                if *muted {
                    project.muted_audio_tracks.insert(track_name.clone());
                } else {
                    project.muted_audio_tracks.remove(track_name);
                }
                *muted = current;
                Ok(Some(EditTarget::AudioTrackMute(track_name.clone())))
            }
            Self::VideoClipSlot { clip_id, clip } => {
                if let Some(next_clip) = clip.as_ref() {
                    ensure!(
                        next_clip.id == *clip_id,
                        "映像クリップ ID が一致しません ({} != {})",
                        next_clip.id,
                        clip_id
                    );
                    let limit = if next_clip.source.as_os_str().is_empty()
                        || next_clip.source == project.video
                    {
                        duration
                    } else {
                        MAX_DURATION
                    };
                    next_clip.validate(limit)?;
                    if !project.video_tracks.is_empty() {
                        ensure!(
                            project
                                .video_tracks
                                .iter()
                                .any(|t| t.id == next_clip.track_id),
                            "映像トラックが見つかりません: {}",
                            next_clip.track_id
                        );
                    }
                }
                let existing_idx = project.video_clips.iter().position(|c| c.id == *clip_id);
                let existing = existing_idx.map(|idx| project.video_clips[idx].clone());
                if existing == *clip {
                    return Ok(None);
                }
                let next = clip.take();
                match (existing_idx, next) {
                    (Some(idx), Some(updated)) => {
                        let prev = mem::replace(&mut project.video_clips[idx], updated);
                        *clip = Some(prev);
                    }
                    (Some(idx), None) => {
                        let prev = project.video_clips.remove(idx);
                        *clip = Some(prev);
                    }
                    (None, Some(inserted)) => {
                        project.video_clips.push(inserted);
                        *clip = None;
                    }
                    (None, None) => return Ok(None),
                }
                project
                    .video_clips
                    .sort_by_key(|c| (c.timeline_start_us, c.id.clone()));
                Ok(Some(EditTarget::VideoClip(clip_id.clone())))
            }
            Self::AudioClipSlot { clip_id, clip } => {
                if let Some(next_clip) = clip.as_ref() {
                    ensure!(
                        next_clip.id == *clip_id,
                        "音声クリップ ID が一致しません ({} != {})",
                        next_clip.id,
                        clip_id
                    );
                    next_clip.validate()?;
                    ensure!(
                        project.audio.iter().any(|t| t.name == next_clip.track_id),
                        "音声トラックが見つかりません: {}",
                        next_clip.track_id
                    );
                }
                let existing_idx = project.audio_clips.iter().position(|c| c.id == *clip_id);
                let existing = existing_idx.map(|idx| project.audio_clips[idx].clone());
                if existing == *clip {
                    return Ok(None);
                }
                let next = clip.take();
                match (existing_idx, next) {
                    (Some(idx), Some(updated)) => {
                        let prev = mem::replace(&mut project.audio_clips[idx], updated);
                        *clip = Some(prev);
                    }
                    (Some(idx), None) => {
                        let prev = project.audio_clips.remove(idx);
                        *clip = Some(prev);
                    }
                    (None, Some(inserted)) => {
                        project.audio_clips.push(inserted);
                        *clip = None;
                    }
                    (None, None) => return Ok(None),
                }
                project
                    .audio_clips
                    .sort_by_key(|c| (c.timeline_start_us, c.id.clone()));
                Ok(Some(EditTarget::AudioClip(clip_id.clone())))
            }
            Self::CaptionSlot {
                caption_id,
                caption,
            } => {
                if let Some(next_cap) = caption.as_ref() {
                    ensure!(
                        next_cap.id == *caption_id && !caption_id.is_empty(),
                        "字幕 ID が一致しません"
                    );
                    ensure!(
                        next_cap.start_us >= 0
                            && next_cap.start_us < next_cap.end_us
                            && next_cap.end_us <= MAX_DURATION,
                        "有効な字幕の開始・終了時刻を指定してください"
                    );
                }
                let existing_idx = project.captions.iter().position(|c| c.id == *caption_id);
                let existing = existing_idx.map(|idx| project.captions[idx].clone());
                if existing == *caption {
                    return Ok(None);
                }
                let next = caption.take();
                match (existing_idx, next) {
                    (Some(idx), Some(updated)) => {
                        let prev = mem::replace(&mut project.captions[idx], updated);
                        *caption = Some(prev);
                        project.edited_caption_ids.insert(caption_id.clone());
                    }
                    (Some(idx), None) => {
                        let prev = project.captions.remove(idx);
                        *caption = Some(prev);
                    }
                    (None, Some(inserted)) => {
                        project.captions.push(inserted);
                        *caption = None;
                        project.edited_caption_ids.insert(caption_id.clone());
                    }
                    (None, None) => return Ok(None),
                }
                project.captions.sort_by_key(|c| c.start_us);
                Ok(Some(EditTarget::CaptionSlot(caption_id.clone())))
            }
            Self::ScopedSubtitleStyle { scope, patch } => {
                if let Some(p) = patch.as_ref() {
                    p.validate()?;
                }
                match scope {
                    SubtitleStyleScopeKey::Project => {
                        let next_patch = patch.clone().unwrap_or_default();
                        if project.project_subtitle_style_patch == next_patch {
                            return Ok(None);
                        }
                        let prev =
                            mem::replace(&mut project.project_subtitle_style_patch, next_patch);
                        *patch = if prev.is_empty() { None } else { Some(prev) };
                    }
                    SubtitleStyleScopeKey::Speaker { speaker } => {
                        ensure!(!speaker.is_empty(), "話者名が空です");
                        let existing = project.speaker_subtitle_styles.get(speaker).cloned();
                        if existing == *patch {
                            return Ok(None);
                        }
                        let prev = match patch.take() {
                            Some(p) if !p.is_empty() => {
                                project.speaker_subtitle_styles.insert(speaker.clone(), p)
                            }
                            _ => project.speaker_subtitle_styles.remove(speaker),
                        };
                        *patch = prev;
                    }
                    SubtitleStyleScopeKey::Subtitle { subtitle_id } => {
                        ensure!(
                            project.captions.iter().any(|c| c.id == *subtitle_id),
                            "対象の字幕が見つかりません: {subtitle_id}"
                        );
                        let existing = project.subtitle_style_overrides.get(subtitle_id).cloned();
                        if existing == *patch {
                            return Ok(None);
                        }
                        let prev = match patch.take() {
                            Some(p) if !p.is_empty() => project
                                .subtitle_style_overrides
                                .insert(subtitle_id.clone(), p),
                            _ => project.subtitle_style_overrides.remove(subtitle_id),
                        };
                        *patch = prev;
                    }
                }
                Ok(Some(EditTarget::ScopedSubtitleStyle(
                    scope.dependency_key(),
                )))
            }
            Self::GraphNodeSlot {
                node_id,
                node,
                detached_connections,
            } => {
                let mut candidate_graph = project.processing_graph.clone();
                let existing_idx = candidate_graph.nodes.iter().position(|n| n.id == *node_id);
                let existing = existing_idx.map(|idx| candidate_graph.nodes[idx].clone());
                if existing == *node && detached_connections.is_empty() {
                    return Ok(None);
                }
                let mut next_detached = Vec::new();
                match (existing_idx, node.as_ref()) {
                    (Some(idx), Some(updated)) => {
                        ensure!(updated.id == *node_id, "ノード ID が一致しません");
                        candidate_graph.nodes[idx] = updated.clone();
                    }
                    (Some(idx), None) => {
                        candidate_graph.nodes.remove(idx);
                        candidate_graph.connections.retain(|conn| {
                            let touches =
                                conn.from_node_id == *node_id || conn.to_node_id == *node_id;
                            if touches {
                                next_detached.push(conn.clone());
                            }
                            !touches
                        });
                    }
                    (None, Some(inserted)) => {
                        ensure!(inserted.id == *node_id, "ノード ID が一致しません");
                        candidate_graph.nodes.push(inserted.clone());
                        for conn in detached_connections.iter() {
                            if !candidate_graph.connections.contains(conn) {
                                candidate_graph.connections.push(conn.clone());
                            }
                        }
                    }
                    (None, None) => return Ok(None),
                }
                candidate_graph.validate(&project.audio, &project.video_tracks)?;
                project.processing_graph = candidate_graph;
                *node = existing;
                *detached_connections = next_detached;
                Ok(Some(EditTarget::GraphNode(node_id.clone())))
            }
            Self::GraphConnectionSlot {
                connection,
                present,
            } => {
                let currently_present = project.processing_graph.connections.contains(connection);
                if currently_present == *present {
                    return Ok(None);
                }
                let mut candidate_graph = project.processing_graph.clone();
                if *present {
                    candidate_graph.connections.push(connection.clone());
                } else {
                    candidate_graph.connections.retain(|c| c != connection);
                }
                candidate_graph.validate(&project.audio, &project.video_tracks)?;
                project.processing_graph = candidate_graph;
                *present = currently_present;
                Ok(Some(EditTarget::GraphConnection))
            }
            Self::VideoCanvas(canvas) => {
                canvas.validate()?;
                if project.canvas == *canvas {
                    return Ok(None);
                }
                mem::swap(&mut project.canvas, canvas);
                Ok(Some(EditTarget::VideoCanvas))
            }
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeActor {
    Human,
    Ai,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct HistoryEntry {
    pub id: String,
    pub revision: u64,
    pub actor: ChangeActor,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_of: Option<String>,
    pub inverse_edits: Vec<Edit>,
    pub touched_targets: BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub affected_timeline_range_us: Option<[i64; 2]>,
    #[serde(default)]
    pub shifts_or_removes_timeline: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollbackPolicy {
    InspectOnly,
    PreserveIndependent,
    CascadeWithConfirmation,
}

impl RollbackPolicy {
    pub fn parse(raw: &str) -> Result<Self> {
        match raw {
            "inspect_only" => Ok(Self::InspectOnly),
            "preserve_independent" => Ok(Self::PreserveIndependent),
            "cascade_with_confirmation" => Ok(Self::CascadeWithConfirmation),
            other => bail!(
                "未対応の dependency_policy です: {other} (inspect_only / preserve_independent / cascade_with_confirmation)"
            ),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImpactedDescendant {
    pub history_entry_id: String,
    pub revision: u64,
    pub summary: String,
    pub reason: String,
    pub shared_targets: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackAnalysis {
    pub target_history_entry_id: String,
    pub target_summary: String,
    pub impacted_descendants: Vec<ImpactedDescendant>,
    pub independent_descendants: Vec<String>,
    pub requires_explicit_confirmation: bool,
}

#[derive(Default)]
pub struct EditHistory {
    undo: Vec<Edit>,
    redo: Vec<Edit>,
    entries: Vec<HistoryEntry>,
    next_entry_seq: u64,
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

    pub fn entries(&self) -> &[HistoryEntry] {
        &self.entries
    }

    pub fn entry(&self, id: &str) -> Option<&HistoryEntry> {
        self.entries.iter().find(|entry| entry.id == id)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_entry(
        &mut self,
        revision: u64,
        actor: ChangeActor,
        summary: impl Into<String>,
        rollback_of: Option<String>,
        inverse_edits: Vec<Edit>,
        touched_targets: BTreeSet<String>,
        affected_timeline_range_us: Option<[i64; 2]>,
        shifts_or_removes_timeline: bool,
    ) -> &HistoryEntry {
        self.next_entry_seq += 1;
        let id = format!("chg_{:03}", self.next_entry_seq);
        self.entries.push(HistoryEntry {
            id,
            revision,
            actor,
            summary: summary.into(),
            rollback_of,
            inverse_edits,
            touched_targets,
            affected_timeline_range_us,
            shifts_or_removes_timeline,
        });
        self.entries.last().expect("just pushed history entry")
    }

    /// Computes which later history entries depend on `target_id` (directly or transitively).
    pub fn analyze_rollback(&self, target_id: &str) -> Result<RollbackAnalysis> {
        let target_idx = self
            .entries
            .iter()
            .position(|entry| entry.id == target_id)
            .with_context(|| format!("作業履歴の変更 ID が見つかりません: {target_id}"))?;
        let target = &self.entries[target_idx];

        let mut impacted_indices: BTreeSet<usize> = BTreeSet::new();
        let mut impacted_targets: BTreeSet<String> = target.touched_targets.clone();
        let mut impacted_structural_ranges: Vec<[i64; 2]> = Vec::new();
        if target.shifts_or_removes_timeline {
            if let Some(range) = target.affected_timeline_range_us {
                impacted_structural_ranges.push(range);
            } else {
                impacted_structural_ranges.push([0, MAX_DURATION]);
            }
        }

        let mut impacted_descendants = Vec::new();
        let mut independent_descendants = Vec::new();

        for (offset, later) in self.entries[target_idx + 1..].iter().enumerate() {
            let later_idx = target_idx + 1 + offset;
            let shared: Vec<String> = later
                .touched_targets
                .intersection(&impacted_targets)
                .cloned()
                .collect();

            let range_conflict = if let Some([ls, le]) = later.affected_timeline_range_us {
                impacted_structural_ranges
                    .iter()
                    .any(|&[ts, te]| ls < te && le > ts)
            } else {
                false
            };

            let linked_rollback = later.rollback_of.as_deref().is_some_and(|ref_id| {
                ref_id == target_id
                    || impacted_indices
                        .iter()
                        .any(|&i| self.entries[i].id == ref_id)
            });

            if !shared.is_empty() || range_conflict || linked_rollback {
                impacted_indices.insert(later_idx);
                impacted_targets.extend(later.touched_targets.iter().cloned());
                if later.shifts_or_removes_timeline {
                    if let Some(range) = later.affected_timeline_range_us {
                        impacted_structural_ranges.push(range);
                    } else {
                        impacted_structural_ranges.push([0, MAX_DURATION]);
                    }
                }
                let reason = if !shared.is_empty() {
                    format!("同一対象 ({}) に対する後続変更", shared.join(", "))
                } else if range_conflict {
                    "対象変更のタイムライン区間に依存する後続変更".to_owned()
                } else {
                    "対象変更を参照する後続の差し戻し".to_owned()
                };
                impacted_descendants.push(ImpactedDescendant {
                    history_entry_id: later.id.clone(),
                    revision: later.revision,
                    summary: later.summary.clone(),
                    reason,
                    shared_targets: shared,
                });
            } else {
                independent_descendants.push(later.id.clone());
            }
        }

        let requires_explicit_confirmation = !impacted_descendants.is_empty();
        Ok(RollbackAnalysis {
            target_history_entry_id: target.id.clone(),
            target_summary: target.summary.clone(),
            impacted_descendants,
            independent_descendants,
            requires_explicit_confirmation,
        })
    }

    /// Builds the ordered list of edits that undo `target_id` (and optionally its impacted
    /// descendants in reverse chronological order) while preserving independent later changes.
    pub fn build_rollback_edits(&self, target_id: &str, cascade: bool) -> Result<Vec<Edit>> {
        let analysis = self.analyze_rollback(target_id)?;
        if !cascade && !analysis.impacted_descendants.is_empty() {
            bail!(
                "後続の依存変更が {} 件あるため明示確認が必要です",
                analysis.impacted_descendants.len()
            );
        }
        let mut ops = Vec::new();
        if cascade {
            for desc in analysis.impacted_descendants.iter().rev() {
                if let Some(entry) = self.entry(&desc.history_entry_id) {
                    ops.extend(entry.inverse_edits.iter().cloned());
                }
            }
        }
        let target = self
            .entry(target_id)
            .with_context(|| format!("作業履歴の変更 ID が見つかりません: {target_id}"))?;
        ops.extend(target.inverse_edits.iter().cloned());
        ensure!(
            !ops.is_empty(),
            "変更 {target_id} に対応する打ち消し操作がありません"
        );
        Ok(ops)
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
            entries: Vec::new(),
            next_entry_seq: 0,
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

    /// Applies `edit` and returns `(Option<EditTarget>, Edit)` where the returned `Edit` is the
    /// exact inverse edit recorded on the undo stack.
    pub(crate) fn apply_with_inverse(
        &mut self,
        project: &mut Project,
        duration: i64,
        mut edit: Edit,
    ) -> Result<Option<(EditTarget, Edit)>> {
        let target = edit.exchange(project, duration)?;
        if let Some(target) = target {
            let inverse = edit.clone();
            self.undo.push(edit);
            self.redo.clear();
            Ok(Some((target, inverse)))
        } else {
            Ok(None)
        }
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
    // Fast path for legacy v1/v2 edit types avoids cloning large caption lists unnecessarily.
    let all_legacy = edits.iter().all(|edit| {
        matches!(
            edit,
            Edit::Caption { .. }
                | Edit::CaptionTiming { .. }
                | Edit::Clip(_)
                | Edit::ClipWithCaptionBasis { .. }
                | Edit::SubtitleStyle(_)
                | Edit::AudioTrackGain { .. }
        )
    });
    if !all_legacy {
        let mut sim = project.clone();
        for edit in edits.iter().rev() {
            let mut candidate = edit.clone();
            let applied = candidate.exchange(&mut sim, duration)?;
            ensure!(applied.is_some(), "作業履歴の変更前後が同じです");
        }
        return Ok(());
    }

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
            _ => unreachable!("checked all_legacy above"),
        }
    }
    Ok(())
}

/// Computes touched dependency keys, timeline span, and structural flag for a batch of edits.
pub(crate) fn summarize_edit_batch(
    project: &Project,
    edits: &[Edit],
) -> (BTreeSet<String>, Option<[i64; 2]>, bool) {
    let mut targets = BTreeSet::new();
    let mut min_us: Option<i64> = None;
    let mut max_us: Option<i64> = None;
    let mut structural = false;
    for edit in edits {
        targets.insert(edit.dependency_key());
        if edit.is_timeline_structural() {
            structural = true;
        }
        if let Some([s, e]) = edit.timeline_span(project) {
            min_us = Some(min_us.map_or(s, |cur| cur.min(s)));
            max_us = Some(max_us.map_or(e, |cur| cur.max(e)));
        }
    }
    (targets, min_us.zip(max_us).map(|(a, b)| [a, b]), structural)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::{
        CanvasAspect, CanvasFitMode, ClipTransform, DEFAULT_VIDEO_TRACK_ID, GraphNodeKind, SECOND,
        Track,
    };
    use std::collections::BTreeMap;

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

    #[test]
    fn v3_edits_are_reversible_and_dependency_analysis_detects_independent_vs_dependent()
    -> Result<()> {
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
            start_us: 0,
            end_us: 1_000_000,
            speaker: "話者A".into(),
            text: "元テキスト".into(),
        });

        let mut history = EditHistory::default();

        // Change 1: Add a limiter node and set canvas to 9:16
        let e1a = Edit::GraphNodeSlot {
            node_id: "lim_1".into(),
            node: Some(GraphNode {
                id: "lim_1".into(),
                kind: GraphNodeKind::Audio,
                filter: "alimiter".into(),
                target_track_id: Some("voice".into()),
                params: BTreeMap::new(),
            }),
            detached_connections: Vec::new(),
        };
        let e1b = Edit::VideoCanvas(VideoCanvas {
            aspect_ratio: CanvasAspect::Portrait9x16,
            fit_mode: CanvasFitMode::Cover,
            crop_x: 0.5,
            crop_y: 0.5,
            background_color: [0, 0, 0],
        });
        let (targets1, span1, struct1) =
            summarize_edit_batch(&project, &[e1a.clone(), e1b.clone()]);
        let (_, inv1a) = history
            .apply_with_inverse(&mut project, 10 * SECOND, e1a)?
            .unwrap();
        let (_, inv1b) = history
            .apply_with_inverse(&mut project, 10 * SECOND, e1b)?
            .unwrap();
        let chg1_id = history
            .record_entry(
                2,
                ChangeActor::Ai,
                "リミッターと9:16",
                None,
                vec![inv1b, inv1a],
                targets1,
                span1,
                struct1,
            )
            .id
            .clone();

        // Change 2 (independent): edit caption text
        let e2 = Edit::Caption {
            row: 0,
            id: "sub_1".into(),
            speaker: "話者A".into(),
            text: "修正テキスト".into(),
        };
        let (targets2, span2, struct2) = summarize_edit_batch(&project, std::slice::from_ref(&e2));
        let (_, inv2) = history
            .apply_with_inverse(&mut project, 10 * SECOND, e2)?
            .unwrap();
        history.record_entry(
            3,
            ChangeActor::Human,
            "字幕修正",
            None,
            vec![inv2],
            targets2,
            span2,
            struct2,
        );

        let analysis = history.analyze_rollback(&chg1_id)?;
        assert!(analysis.impacted_descendants.is_empty());
        assert_eq!(analysis.independent_descendants, vec!["chg_002"]);
        assert!(!analysis.requires_explicit_confirmation);

        // Apply rollback of chg_001 while preserving independent chg_002!
        let rollback_ops = history.build_rollback_edits(&chg1_id, false)?;
        for op in rollback_ops {
            history.apply(&mut project, 10 * SECOND, op)?;
        }
        assert!(project.processing_graph.nodes.is_empty());
        assert_eq!(project.canvas.aspect_ratio, CanvasAspect::Source);
        assert_eq!(project.captions[0].text, "修正テキスト");

        // Now test dependent change: add clip_1 in [0..2s], then add caption in [0.5..1.5s]
        let e3 = Edit::VideoClipSlot {
            clip_id: "clip_1".into(),
            clip: Some(VideoClip {
                id: "clip_1".into(),
                track_id: DEFAULT_VIDEO_TRACK_ID.into(),
                source: Default::default(),
                source_start_us: 0,
                source_end_us: 2 * SECOND,
                timeline_start_us: 0,
                speed: 1.0,
                transform: ClipTransform::default(),
            }),
        };
        let (targets3, span3, struct3) = summarize_edit_batch(&project, std::slice::from_ref(&e3));
        let (_, inv3) = history
            .apply_with_inverse(&mut project, 10 * SECOND, e3)?
            .unwrap();
        let chg3_id = history
            .record_entry(
                4,
                ChangeActor::Ai,
                "クリップ追加",
                None,
                vec![inv3],
                targets3,
                span3,
                struct3,
            )
            .id
            .clone();

        let e4 = Edit::CaptionSlot {
            caption_id: "sub_2".into(),
            caption: Some(Caption {
                id: "sub_2".into(),
                start_us: 500_000,
                end_us: 1_500_000,
                speaker: "話者A".into(),
                text: "クリップ上の字幕".into(),
            }),
        };
        let (targets4, span4, struct4) = summarize_edit_batch(&project, std::slice::from_ref(&e4));
        let (_, inv4) = history
            .apply_with_inverse(&mut project, 10 * SECOND, e4)?
            .unwrap();
        history.record_entry(
            5,
            ChangeActor::Ai,
            "クリップ上字幕追加",
            None,
            vec![inv4],
            targets4,
            span4,
            struct4,
        );

        let dep_analysis = history.analyze_rollback(&chg3_id)?;
        assert_eq!(dep_analysis.impacted_descendants.len(), 1);
        assert_eq!(
            dep_analysis.impacted_descendants[0].history_entry_id,
            "chg_004"
        );
        assert!(dep_analysis.requires_explicit_confirmation);
        assert!(history.build_rollback_edits(&chg3_id, false).is_err());

        let cascade_ops = history.build_rollback_edits(&chg3_id, true)?;
        for op in cascade_ops {
            history.apply(&mut project, 10 * SECOND, op)?;
        }
        assert!(project.video_clips.is_empty());
        assert!(!project.captions.iter().any(|c| c.id == "sub_2"));
        Ok(())
    }
}
