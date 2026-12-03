//! Translates MCP `EditOperation` JSON payloads into atomic, validated `meditor_core::history::Edit` sequences.

use crate::tools::ToolError;
use meditor_core::{
    history::{Edit, SubtitleStyleScopeKey},
    project::{
        AudioClip, CanvasAspect, CanvasFitMode, Caption, ClipRange, ClipTransform,
        DEFAULT_VIDEO_TRACK_ID, GraphConnection, GraphNode, GraphNodeKind, MAX_DURATION, Project,
        VideoClip, infer_filter_kind,
    },
    proposal::db_to_linear_gain,
    subtitle_style::{SubtitleBackground, SubtitleStylePatch},
};
use serde_json::{Value, json};
use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
};

pub(crate) struct TranslatedBatch {
    pub edits: Vec<Edit>,
    pub affected_subtitles: BTreeSet<String>,
    pub affected_tracks: BTreeSet<String>,
    pub affected_clips: BTreeSet<String>,
    pub affected_nodes: BTreeSet<String>,
    pub clip_changed: bool,
    pub style_changed: bool,
    pub canvas_changed: bool,
    pub affected_range_us: Option<[i64; 2]>,
}

fn op_err(op_idx: usize, message: impl Into<String>) -> ToolError {
    ToolError::new("VALIDATION_FAILED", message).with_detail("operation_index", json!(op_idx))
}

fn ensure_materialized_video_clips(working: &mut Project, duration_us: i64, edits: &mut Vec<Edit>) {
    if !working.video_clips.is_empty() {
        return;
    }
    let range = working.playback_range(duration_us);
    let track_id = working
        .video_tracks
        .first()
        .map(|t| t.id.clone())
        .unwrap_or_else(|| DEFAULT_VIDEO_TRACK_ID.to_owned());
    let initial = VideoClip {
        id: "clip_01".to_owned(),
        track_id,
        source: PathBuf::new(),
        source_start_us: range.source_start_us,
        source_end_us: range.source_end_us,
        timeline_start_us: 0,
        speed: 1.0,
        transform: ClipTransform::default(),
    };
    working.video_clips.push(initial.clone());
    edits.push(Edit::VideoClipSlot {
        clip_id: initial.id.clone(),
        clip: Some(initial),
    });
}

fn next_unique_id(prefix: &str, existing: impl Fn(&str) -> bool) -> String {
    let mut seq = 1usize;
    loop {
        let candidate = format!("{prefix}_{seq:02}");
        if !existing(&candidate) {
            return candidate;
        }
        seq += 1;
    }
}

pub(crate) fn translate_operations(
    base_project: &Project,
    duration_us: i64,
    ops: &[Value],
) -> Result<TranslatedBatch, ToolError> {
    if ops.is_empty() {
        return Err(op_err(0, "operations には 1 件以上の編集操作が必要です"));
    }

    let mut working = base_project.clone();
    let mut edits = Vec::new();
    let mut affected_subtitles = BTreeSet::new();
    let mut affected_tracks = BTreeSet::new();
    let mut affected_clips = BTreeSet::new();
    let mut affected_nodes = BTreeSet::new();
    let mut clip_changed = false;
    let mut style_changed = false;
    let mut canvas_changed = false;
    let mut min_us: Option<i64> = None;
    let mut max_us: Option<i64> = None;

    let mut record_span = |start: i64, end: i64| {
        min_us = Some(min_us.map_or(start, |cur| cur.min(start)));
        max_us = Some(max_us.map_or(end, |cur| cur.max(end)));
    };

    for (op_idx, op_val) in ops.iter().enumerate() {
        let Some(op_name) = op_val.get("op").and_then(Value::as_str) else {
            return Err(op_err(op_idx, "各編集操作には op フィールドが必須です"));
        };
        match op_name {
            "subtitle.add" => {
                let start_us = op_val
                    .get("start_us")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| op_err(op_idx, "subtitle.add には start_us が必須です"))?;
                let end_us = op_val
                    .get("end_us")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| op_err(op_idx, "subtitle.add には end_us が必須です"))?;
                if start_us < 0 || start_us >= end_us || end_us > MAX_DURATION {
                    return Err(op_err(
                        op_idx,
                        format!("subtitle.add の区間 [{start_us}, {end_us}) が無効です"),
                    ));
                }
                let speaker = op_val
                    .get("speaker")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_owned();
                let text = op_val
                    .get("text")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "subtitle.add には text が必須です"))?
                    .to_owned();
                let subtitle_id = match op_val.get("subtitle_id").and_then(Value::as_str) {
                    Some(id) if !id.is_empty() => {
                        if working.captions.iter().any(|c| c.id == id) {
                            return Err(op_err(op_idx, format!("字幕 ID が重複しています: {id}")));
                        }
                        id.to_owned()
                    }
                    _ => next_unique_id("sub", |id| working.captions.iter().any(|c| c.id == id)),
                };
                let cap = Caption {
                    id: subtitle_id.clone(),
                    start_us,
                    end_us,
                    speaker,
                    text,
                };
                working.captions.push(cap.clone());
                working.captions.sort_by_key(|c| c.start_us);
                record_span(start_us, end_us);
                affected_subtitles.insert(subtitle_id.clone());
                edits.push(Edit::CaptionSlot {
                    caption_id: subtitle_id,
                    caption: Some(cap),
                });
            }
            "subtitle.update" => {
                let subtitle_id = op_val
                    .get("subtitle_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "subtitle.update には subtitle_id が必須です"))?;
                let (row, current) = working
                    .captions
                    .iter()
                    .enumerate()
                    .find(|(_, c)| c.id == subtitle_id)
                    .map(|(i, c)| (i, c.clone()))
                    .ok_or_else(|| {
                        op_err(op_idx, format!("対象の字幕が見つかりません: {subtitle_id}"))
                    })?;

                let new_speaker = op_val.get("speaker").and_then(Value::as_str);
                let new_text = op_val.get("text").and_then(Value::as_str);
                let new_start = op_val.get("start_us").and_then(Value::as_i64);
                let new_end = op_val.get("end_us").and_then(Value::as_i64);

                if new_speaker.is_none()
                    && new_text.is_none()
                    && new_start.is_none()
                    && new_end.is_none()
                {
                    return Err(op_err(
                        op_idx,
                        "subtitle.update には speaker / text / start_us / end_us のいずれかが必要です",
                    ));
                }

                record_span(current.start_us, current.end_us);
                if new_speaker.is_some() || new_text.is_some() {
                    let speaker = new_speaker.unwrap_or(&current.speaker).to_owned();
                    let text = new_text.unwrap_or(&current.text).to_owned();
                    working.captions[row].speaker = speaker.clone();
                    working.captions[row].text = text.clone();
                    edits.push(Edit::Caption {
                        row,
                        id: subtitle_id.to_owned(),
                        speaker,
                        text,
                    });
                }
                if new_start.is_some() || new_end.is_some() {
                    let start_us = new_start.unwrap_or(current.start_us);
                    let end_us = new_end.unwrap_or(current.end_us);
                    if start_us < 0 || start_us >= end_us || end_us > MAX_DURATION {
                        return Err(op_err(
                            op_idx,
                            format!("字幕 {subtitle_id} の時刻 [{start_us}, {end_us}) が無効です"),
                        ));
                    }
                    record_span(start_us, end_us);
                    working.captions[row].start_us = start_us;
                    working.captions[row].end_us = end_us;
                    edits.push(Edit::CaptionTiming {
                        row,
                        id: subtitle_id.to_owned(),
                        start_us,
                        end_us,
                    });
                }
                affected_subtitles.insert(subtitle_id.to_owned());
            }
            "subtitle.shift_batch" => {
                let ids = op_val
                    .get("subtitle_ids")
                    .and_then(Value::as_array)
                    .filter(|arr| !arr.is_empty())
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            "subtitle.shift_batch には 1 件以上の subtitle_ids が必須です",
                        )
                    })?;
                let delta_us = op_val
                    .get("delta_us")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        op_err(op_idx, "subtitle.shift_batch には整数 delta_us が必須です")
                    })?;
                for id_val in ids {
                    let Some(subtitle_id) = id_val.as_str() else {
                        return Err(op_err(
                            op_idx,
                            "subtitle_ids は文字列配列で指定してください",
                        ));
                    };
                    let (row, current) = working
                        .captions
                        .iter()
                        .enumerate()
                        .find(|(_, c)| c.id == subtitle_id)
                        .map(|(i, c)| (i, c.clone()))
                        .ok_or_else(|| {
                            op_err(op_idx, format!("対象の字幕が見つかりません: {subtitle_id}"))
                        })?;
                    let start_us = current.start_us.saturating_add(delta_us);
                    let end_us = current.end_us.saturating_add(delta_us);
                    if start_us < 0 || start_us >= end_us || end_us > MAX_DURATION {
                        return Err(op_err(
                            op_idx,
                            format!("シフト後の字幕時刻 [{start_us}, {end_us}) が無効です"),
                        ));
                    }
                    record_span(current.start_us, current.end_us);
                    record_span(start_us, end_us);
                    working.captions[row].start_us = start_us;
                    working.captions[row].end_us = end_us;
                    edits.push(Edit::CaptionTiming {
                        row,
                        id: subtitle_id.to_owned(),
                        start_us,
                        end_us,
                    });
                    affected_subtitles.insert(subtitle_id.to_owned());
                }
            }
            "subtitle.split" => {
                let subtitle_id = op_val
                    .get("subtitle_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "subtitle.split には subtitle_id が必須です"))?;
                let split_us = op_val
                    .get("split_us")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| op_err(op_idx, "subtitle.split には split_us が必須です"))?;
                let current = working
                    .captions
                    .iter()
                    .find(|c| c.id == subtitle_id)
                    .cloned()
                    .ok_or_else(|| {
                        op_err(op_idx, format!("対象の字幕が見つかりません: {subtitle_id}"))
                    })?;
                if split_us <= current.start_us || split_us >= current.end_us {
                    return Err(op_err(
                        op_idx,
                        format!(
                            "split_us ({split_us}) は字幕区間 ({}, {}) の内部である必要があります",
                            current.start_us, current.end_us
                        ),
                    ));
                }
                let new_id = match op_val.get("new_subtitle_id").and_then(Value::as_str) {
                    Some(id) if !id.is_empty() => {
                        if working.captions.iter().any(|c| c.id == id) {
                            return Err(op_err(op_idx, format!("字幕 ID が重複しています: {id}")));
                        }
                        id.to_owned()
                    }
                    _ => next_unique_id("sub", |id| working.captions.iter().any(|c| c.id == id)),
                };
                let first_text = op_val
                    .get("first_text")
                    .and_then(Value::as_str)
                    .unwrap_or(&current.text)
                    .to_owned();
                let second_text = op_val
                    .get("second_text")
                    .and_then(Value::as_str)
                    .unwrap_or(&current.text)
                    .to_owned();

                let left = Caption {
                    id: current.id.clone(),
                    start_us: current.start_us,
                    end_us: split_us,
                    speaker: current.speaker.clone(),
                    text: first_text,
                };
                let right = Caption {
                    id: new_id.clone(),
                    start_us: split_us,
                    end_us: current.end_us,
                    speaker: current.speaker,
                    text: second_text,
                };
                if let Some(slot) = working.captions.iter_mut().find(|c| c.id == left.id) {
                    *slot = left.clone();
                }
                working.captions.push(right.clone());
                working.captions.sort_by_key(|c| c.start_us);
                record_span(left.start_us, right.end_us);
                affected_subtitles.insert(left.id.clone());
                affected_subtitles.insert(right.id.clone());
                edits.push(Edit::CaptionSlot {
                    caption_id: left.id.clone(),
                    caption: Some(left),
                });
                edits.push(Edit::CaptionSlot {
                    caption_id: right.id.clone(),
                    caption: Some(right),
                });
            }
            "subtitle.merge" => {
                let ids: Vec<String> = op_val
                    .get("subtitle_ids")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                if ids.len() < 2 {
                    return Err(op_err(
                        op_idx,
                        "subtitle.merge には 2 件以上の subtitle_ids が必須です",
                    ));
                }
                let separator = op_val
                    .get("separator")
                    .and_then(Value::as_str)
                    .unwrap_or(" ");
                let mut found = Vec::with_capacity(ids.len());
                for id in &ids {
                    let cap = working
                        .captions
                        .iter()
                        .find(|c| c.id == *id)
                        .cloned()
                        .ok_or_else(|| {
                            op_err(op_idx, format!("対象の字幕が見つかりません: {id}"))
                        })?;
                    found.push(cap);
                }
                found.sort_by_key(|c| c.start_us);
                let merged_id = found[0].id.clone();
                let merged = Caption {
                    id: merged_id.clone(),
                    start_us: found.iter().map(|c| c.start_us).min().unwrap(),
                    end_us: found.iter().map(|c| c.end_us).max().unwrap(),
                    speaker: found[0].speaker.clone(),
                    text: found
                        .iter()
                        .map(|c| c.text.as_str())
                        .collect::<Vec<_>>()
                        .join(separator),
                };
                if let Some(slot) = working.captions.iter_mut().find(|c| c.id == merged_id) {
                    *slot = merged.clone();
                }
                edits.push(Edit::CaptionSlot {
                    caption_id: merged_id.clone(),
                    caption: Some(merged.clone()),
                });
                affected_subtitles.insert(merged_id);
                for other in &found[1..] {
                    working.captions.retain(|c| c.id != other.id);
                    edits.push(Edit::CaptionSlot {
                        caption_id: other.id.clone(),
                        caption: None,
                    });
                    affected_subtitles.insert(other.id.clone());
                }
                record_span(merged.start_us, merged.end_us);
            }
            "subtitle.delete" => {
                let subtitle_id = op_val
                    .get("subtitle_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "subtitle.delete には subtitle_id が必須です"))?;
                let existing = working
                    .captions
                    .iter()
                    .find(|c| c.id == subtitle_id)
                    .cloned()
                    .ok_or_else(|| {
                        op_err(op_idx, format!("対象の字幕が見つかりません: {subtitle_id}"))
                    })?;
                working.captions.retain(|c| c.id != subtitle_id);
                record_span(existing.start_us, existing.end_us);
                affected_subtitles.insert(subtitle_id.to_owned());
                edits.push(Edit::CaptionSlot {
                    caption_id: subtitle_id.to_owned(),
                    caption: None,
                });
            }
            "subtitle.set_style" => {
                let scope_str = op_val
                    .get("scope")
                    .and_then(Value::as_str)
                    .unwrap_or("project");
                let patch = parse_style_patch(op_val, op_idx)?;
                patch
                    .validate()
                    .map_err(|err| op_err(op_idx, err.to_string()))?;

                match scope_str {
                    "project" => {
                        let mut style = working.subtitle_style.clone();
                        let mut base_changed = false;
                        if let Some(family) = &patch.font_family {
                            style.font_family = family.clone();
                            base_changed = true;
                        }
                        if let Some(size) = patch.font_size {
                            style.font_size = size;
                            base_changed = true;
                        }
                        if let Some(color) = patch.text_color {
                            style.text_color = color;
                            base_changed = true;
                        }
                        if let Some(color) = patch.outline_color {
                            style.outline_color = color;
                            base_changed = true;
                        }
                        if let Some(width) = patch.outline_width {
                            style.outline_width = width;
                            base_changed = true;
                        }
                        if base_changed {
                            style
                                .validate()
                                .map_err(|err| op_err(op_idx, err.to_string()))?;
                            working.subtitle_style = style.clone();
                            edits.push(Edit::SubtitleStyle(style));
                        }
                        if patch.background.is_some()
                            || patch.clear_background
                            || patch.alignment.is_some()
                        {
                            let mut next_extra = working.project_subtitle_style_patch.clone();
                            let extra_delta = SubtitleStylePatch {
                                background: patch.background,
                                clear_background: patch.clear_background,
                                alignment: patch.alignment,
                                ..Default::default()
                            };
                            next_extra.merge_from(&extra_delta);
                            working.project_subtitle_style_patch = next_extra.clone();
                            edits.push(Edit::ScopedSubtitleStyle {
                                scope: SubtitleStyleScopeKey::Project,
                                patch: if next_extra.is_empty() {
                                    None
                                } else {
                                    Some(next_extra)
                                },
                            });
                        }
                        if !base_changed
                            && patch.background.is_none()
                            && !patch.clear_background
                            && patch.alignment.is_none()
                        {
                            // Keep legacy no-op compatible when caller sends full style matching defaults.
                            working
                                .subtitle_style
                                .validate()
                                .map_err(|e| op_err(op_idx, e.to_string()))?;
                            edits.push(Edit::SubtitleStyle(working.subtitle_style.clone()));
                        }
                        style_changed = true;
                    }
                    "speaker" => {
                        let speaker = op_val
                            .get("speaker")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .ok_or_else(|| {
                                op_err(
                                    op_idx,
                                    "scope=\"speaker\" の subtitle.set_style には speaker が必須です",
                                )
                            })?;
                        let mut merged = working
                            .speaker_subtitle_styles
                            .get(speaker)
                            .cloned()
                            .unwrap_or_default();
                        merged.merge_from(&patch);
                        merged
                            .validate()
                            .map_err(|err| op_err(op_idx, err.to_string()))?;
                        working
                            .speaker_subtitle_styles
                            .insert(speaker.to_owned(), merged.clone());
                        edits.push(Edit::ScopedSubtitleStyle {
                            scope: SubtitleStyleScopeKey::Speaker {
                                speaker: speaker.to_owned(),
                            },
                            patch: Some(merged),
                        });
                        style_changed = true;
                    }
                    "subtitle_ids" => {
                        let ids: Vec<String> = op_val
                            .get("subtitle_ids")
                            .and_then(Value::as_array)
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(Value::as_str)
                                    .map(ToOwned::to_owned)
                                    .collect()
                            })
                            .unwrap_or_default();
                        if ids.is_empty() {
                            return Err(op_err(
                                op_idx,
                                "scope=\"subtitle_ids\" には 1 件以上の subtitle_ids が必須です",
                            ));
                        }
                        for subtitle_id in ids {
                            if !working.captions.iter().any(|c| c.id == subtitle_id) {
                                return Err(op_err(
                                    op_idx,
                                    format!("対象の字幕が見つかりません: {subtitle_id}"),
                                ));
                            }
                            let mut merged = working
                                .subtitle_style_overrides
                                .get(&subtitle_id)
                                .cloned()
                                .unwrap_or_default();
                            merged.merge_from(&patch);
                            merged
                                .validate()
                                .map_err(|err| op_err(op_idx, err.to_string()))?;
                            working
                                .subtitle_style_overrides
                                .insert(subtitle_id.clone(), merged.clone());
                            affected_subtitles.insert(subtitle_id.clone());
                            edits.push(Edit::ScopedSubtitleStyle {
                                scope: SubtitleStyleScopeKey::Subtitle { subtitle_id },
                                patch: Some(merged),
                            });
                        }
                        style_changed = true;
                    }
                    other => {
                        return Err(op_err(
                            op_idx,
                            format!("未対応の subtitle.set_style scope です: {other}"),
                        ));
                    }
                }
            }
            "clip.set_range" => {
                let clear = op_val
                    .get("clear")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let next_clip = if clear {
                    None
                } else {
                    let start = op_val
                        .get("source_start_us")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            op_err(op_idx, "clip.set_range には source_start_us が必須です")
                        })?;
                    let end = op_val
                        .get("source_end_us")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            op_err(op_idx, "clip.set_range には source_end_us が必須です")
                        })?;
                    let range = ClipRange {
                        source_start_us: start,
                        source_end_us: end,
                    };
                    if !range.valid_for(duration_us) {
                        return Err(op_err(
                            op_idx,
                            format!(
                                "クリップ区間 [{start}, {end}) は素材長 {duration_us} us に対して無効です"
                            ),
                        ));
                    }
                    record_span(0, range.duration());
                    Some(range)
                };
                working.clip = next_clip;
                clip_changed = true;
                affected_clips.insert("clip_01".to_owned());
                edits.push(Edit::Clip(next_clip));
            }
            "clip.add" => {
                let media_kind = op_val
                    .get("media_kind")
                    .and_then(Value::as_str)
                    .unwrap_or("video");
                let source_start_us = op_val
                    .get("source_start_us")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| op_err(op_idx, "clip.add には source_start_us が必須です"))?;
                let source_end_us = op_val
                    .get("source_end_us")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| op_err(op_idx, "clip.add には source_end_us が必須です"))?;

                if media_kind == "audio" {
                    let track_id = op_val
                        .get("track_id")
                        .and_then(Value::as_str)
                        .ok_or_else(|| op_err(op_idx, "音声 clip.add には track_id が必須です"))?;
                    if !working.audio.iter().any(|t| t.name == track_id) {
                        return Err(op_err(
                            op_idx,
                            format!("音声トラックが見つかりません: {track_id}"),
                        ));
                    }
                    let clip_id = match op_val.get("clip_id").and_then(Value::as_str) {
                        Some(id) if !id.is_empty() => {
                            if working.audio_clips.iter().any(|c| c.id == id) {
                                return Err(op_err(
                                    op_idx,
                                    format!("音声クリップ ID が重複しています: {id}"),
                                ));
                            }
                            id.to_owned()
                        }
                        _ => next_unique_id("aclip", |id| {
                            working.audio_clips.iter().any(|c| c.id == id)
                        }),
                    };
                    let timeline_start_us = op_val
                        .get("timeline_start_us")
                        .and_then(Value::as_i64)
                        .unwrap_or_else(|| {
                            working
                                .audio_clips
                                .iter()
                                .filter(|c| c.track_id == track_id)
                                .map(AudioClip::timeline_end_us)
                                .max()
                                .unwrap_or(0)
                        });
                    let gain = if let Some(db) = op_val.get("gain_db").and_then(Value::as_f64) {
                        db_to_linear_gain(db).map_err(|r| op_err(op_idx, r))?
                    } else {
                        op_val.get("gain").and_then(Value::as_f64).unwrap_or(1.0)
                    };
                    let fade_in_us = op_val
                        .get("fade_in_us")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let fade_out_us = op_val
                        .get("fade_out_us")
                        .and_then(Value::as_i64)
                        .unwrap_or(0);
                    let new_clip = AudioClip {
                        id: clip_id.clone(),
                        track_id: track_id.to_owned(),
                        source_start_us,
                        source_end_us,
                        timeline_start_us,
                        gain,
                        fade_in_us,
                        fade_out_us,
                    };
                    new_clip
                        .validate()
                        .map_err(|e| op_err(op_idx, e.to_string()))?;
                    record_span(new_clip.timeline_start_us, new_clip.timeline_end_us());
                    working.audio_clips.push(new_clip.clone());
                    affected_clips.insert(clip_id.clone());
                    affected_tracks.insert(track_id.to_owned());
                    edits.push(Edit::AudioClipSlot {
                        clip_id,
                        clip: Some(new_clip),
                    });
                } else {
                    let track_id = op_val
                        .get("track_id")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| {
                            working
                                .video_tracks
                                .first()
                                .map(|t| t.id.clone())
                                .unwrap_or_else(|| DEFAULT_VIDEO_TRACK_ID.to_owned())
                        });
                    if !working.video_tracks.is_empty()
                        && !working.video_tracks.iter().any(|t| t.id == track_id)
                    {
                        return Err(op_err(
                            op_idx,
                            format!("映像トラックが見つかりません: {track_id}"),
                        ));
                    }
                    let clip_id = match op_val.get("clip_id").and_then(Value::as_str) {
                        Some(id) if !id.is_empty() => {
                            if working.video_clips.iter().any(|c| c.id == id) {
                                return Err(op_err(
                                    op_idx,
                                    format!("映像クリップ ID が重複しています: {id}"),
                                ));
                            }
                            id.to_owned()
                        }
                        _ => next_unique_id("clip", |id| {
                            working.video_clips.iter().any(|c| c.id == id)
                        }),
                    };
                    let source = op_val
                        .get("source")
                        .and_then(Value::as_str)
                        .map(PathBuf::from)
                        .unwrap_or_default();
                    let timeline_start_us = op_val
                        .get("timeline_start_us")
                        .and_then(Value::as_i64)
                        .unwrap_or_else(|| {
                            working
                                .video_clips
                                .iter()
                                .filter(|c| c.track_id == track_id)
                                .map(VideoClip::timeline_end_us)
                                .max()
                                .unwrap_or(0)
                        });
                    let speed = op_val.get("speed").and_then(Value::as_f64).unwrap_or(1.0);
                    let new_clip = VideoClip {
                        id: clip_id.clone(),
                        track_id,
                        source,
                        source_start_us,
                        source_end_us,
                        timeline_start_us,
                        speed,
                        transform: ClipTransform::default(),
                    };
                    let limit = if new_clip.source.as_os_str().is_empty()
                        || new_clip.source == working.video
                    {
                        duration_us
                    } else {
                        MAX_DURATION
                    };
                    new_clip
                        .validate(limit)
                        .map_err(|e| op_err(op_idx, e.to_string()))?;
                    record_span(new_clip.timeline_start_us, new_clip.timeline_end_us());
                    working.video_clips.push(new_clip.clone());
                    working
                        .video_clips
                        .sort_by_key(|c| (c.timeline_start_us, c.id.clone()));
                    clip_changed = true;
                    affected_clips.insert(clip_id.clone());
                    edits.push(Edit::VideoClipSlot {
                        clip_id,
                        clip: Some(new_clip),
                    });
                }
            }
            "clip.split" => {
                ensure_materialized_video_clips(&mut working, duration_us, &mut edits);
                let clip_id = op_val
                    .get("clip_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "clip.split には clip_id が必須です"))?;
                let split_us = op_val
                    .get("split_timeline_us")
                    .or_else(|| op_val.get("split_us"))
                    .and_then(Value::as_i64)
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            "clip.split には split_timeline_us (または split_us) が必須です",
                        )
                    })?;
                let current = working
                    .video_clips
                    .iter()
                    .find(|c| c.id == clip_id)
                    .cloned()
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            format!("対象の映像クリップが見つかりません: {clip_id}"),
                        )
                    })?;
                let tl_end = current.timeline_end_us();
                if split_us <= current.timeline_start_us || split_us >= tl_end {
                    return Err(op_err(
                        op_idx,
                        format!(
                            "分割時刻 {split_us} はクリップ {clip_id} のタイムライン区間 ({}, {tl_end}) の内部である必要があります",
                            current.timeline_start_us
                        ),
                    ));
                }
                let split_source_us = current
                    .timeline_to_source_us(split_us)
                    .ok_or_else(|| op_err(op_idx, "分割時刻を素材時刻へ変換できません"))?;
                if split_source_us <= current.source_start_us
                    || split_source_us >= current.source_end_us
                {
                    return Err(op_err(op_idx, "分割後の素材区間が空になります"));
                }
                let new_clip_id = match op_val.get("new_clip_id").and_then(Value::as_str) {
                    Some(id) if !id.is_empty() => {
                        if working.video_clips.iter().any(|c| c.id == id) {
                            return Err(op_err(
                                op_idx,
                                format!("映像クリップ ID が重複しています: {id}"),
                            ));
                        }
                        id.to_owned()
                    }
                    _ => {
                        next_unique_id("clip", |id| working.video_clips.iter().any(|c| c.id == id))
                    }
                };
                let left = VideoClip {
                    source_end_us: split_source_us,
                    ..current.clone()
                };
                let right = VideoClip {
                    id: new_clip_id.clone(),
                    source_start_us: split_source_us,
                    timeline_start_us: split_us,
                    ..current
                };
                if let Some(slot) = working.video_clips.iter_mut().find(|c| c.id == left.id) {
                    *slot = left.clone();
                }
                working.video_clips.push(right.clone());
                working
                    .video_clips
                    .sort_by_key(|c| (c.timeline_start_us, c.id.clone()));
                record_span(left.timeline_start_us, right.timeline_end_us());
                clip_changed = true;
                affected_clips.insert(left.id.clone());
                affected_clips.insert(right.id.clone());
                edits.push(Edit::VideoClipSlot {
                    clip_id: left.id.clone(),
                    clip: Some(left),
                });
                edits.push(Edit::VideoClipSlot {
                    clip_id: right.id.clone(),
                    clip: Some(right),
                });
            }
            "clip.trim" => {
                ensure_materialized_video_clips(&mut working, duration_us, &mut edits);
                let clip_id = op_val
                    .get("clip_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "clip.trim には clip_id が必須です"))?;
                let mut updated = working
                    .video_clips
                    .iter()
                    .find(|c| c.id == clip_id)
                    .cloned()
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            format!("対象の映像クリップが見つかりません: {clip_id}"),
                        )
                    })?;
                let new_start = op_val.get("source_start_us").and_then(Value::as_i64);
                let new_end = op_val.get("source_end_us").and_then(Value::as_i64);
                let new_tl_start = op_val.get("timeline_start_us").and_then(Value::as_i64);
                if new_start.is_none() && new_end.is_none() && new_tl_start.is_none() {
                    return Err(op_err(
                        op_idx,
                        "clip.trim には source_start_us / source_end_us / timeline_start_us のいずれかが必要です",
                    ));
                }
                if let Some(s) = new_start {
                    updated.source_start_us = s;
                }
                if let Some(e) = new_end {
                    updated.source_end_us = e;
                }
                if let Some(tl) = new_tl_start {
                    updated.timeline_start_us = tl;
                }
                let limit =
                    if updated.source.as_os_str().is_empty() || updated.source == working.video {
                        duration_us
                    } else {
                        MAX_DURATION
                    };
                updated
                    .validate(limit)
                    .map_err(|e| op_err(op_idx, e.to_string()))?;
                if let Some(slot) = working.video_clips.iter_mut().find(|c| c.id == clip_id) {
                    *slot = updated.clone();
                }
                record_span(updated.timeline_start_us, updated.timeline_end_us());
                clip_changed = true;
                affected_clips.insert(clip_id.to_owned());
                edits.push(Edit::VideoClipSlot {
                    clip_id: clip_id.to_owned(),
                    clip: Some(updated),
                });
            }
            "clip.move" => {
                ensure_materialized_video_clips(&mut working, duration_us, &mut edits);
                let clip_id = op_val
                    .get("clip_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "clip.move には clip_id が必須です"))?;
                let timeline_start_us = op_val
                    .get("timeline_start_us")
                    .and_then(Value::as_i64)
                    .ok_or_else(|| op_err(op_idx, "clip.move には timeline_start_us が必須です"))?;
                let mut updated = working
                    .video_clips
                    .iter()
                    .find(|c| c.id == clip_id)
                    .cloned()
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            format!("対象の映像クリップが見つかりません: {clip_id}"),
                        )
                    })?;
                if let Some(track_id) = op_val.get("track_id").and_then(Value::as_str) {
                    if !working.video_tracks.iter().any(|t| t.id == track_id) {
                        return Err(op_err(
                            op_idx,
                            format!("映像トラックが見つかりません: {track_id}"),
                        ));
                    }
                    updated.track_id = track_id.to_owned();
                }
                record_span(updated.timeline_start_us, updated.timeline_end_us());
                updated.timeline_start_us = timeline_start_us;
                let limit =
                    if updated.source.as_os_str().is_empty() || updated.source == working.video {
                        duration_us
                    } else {
                        MAX_DURATION
                    };
                updated
                    .validate(limit)
                    .map_err(|e| op_err(op_idx, e.to_string()))?;
                if let Some(slot) = working.video_clips.iter_mut().find(|c| c.id == clip_id) {
                    *slot = updated.clone();
                }
                working
                    .video_clips
                    .sort_by_key(|c| (c.timeline_start_us, c.id.clone()));
                record_span(updated.timeline_start_us, updated.timeline_end_us());
                clip_changed = true;
                affected_clips.insert(clip_id.to_owned());
                edits.push(Edit::VideoClipSlot {
                    clip_id: clip_id.to_owned(),
                    clip: Some(updated),
                });
            }
            "clip.delete" => {
                ensure_materialized_video_clips(&mut working, duration_us, &mut edits);
                let clip_id = op_val
                    .get("clip_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "clip.delete には clip_id が必須です"))?;
                let ripple = op_val
                    .get("ripple")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let target_track_filter = op_val.get("track_id").and_then(Value::as_str);

                let removed = working
                    .video_clips
                    .iter()
                    .find(|c| c.id == clip_id)
                    .cloned()
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            format!("対象の映像クリップが見つかりません: {clip_id}"),
                        )
                    })?;
                let del_start = removed.timeline_start_us;
                let del_end = removed.timeline_end_us();
                let del_dur = del_end - del_start;

                working.video_clips.retain(|c| c.id != clip_id);
                edits.push(Edit::VideoClipSlot {
                    clip_id: clip_id.to_owned(),
                    clip: None,
                });
                affected_clips.insert(clip_id.to_owned());
                clip_changed = true;
                record_span(del_start, del_end);

                if ripple && del_dur > 0 {
                    // Pull later video clips on matching track(s) forward by `del_dur`.
                    let mut shifted_video = Vec::new();
                    for clip in &mut working.video_clips {
                        let matches_track = target_track_filter
                            .is_none_or(|tid| clip.track_id == tid)
                            || clip.track_id == removed.track_id;
                        if matches_track && clip.timeline_start_us >= del_end {
                            clip.timeline_start_us = (clip.timeline_start_us - del_dur).max(0);
                            shifted_video.push(clip.clone());
                        }
                    }
                    for clip in shifted_video {
                        affected_clips.insert(clip.id.clone());
                        record_span(clip.timeline_start_us, clip.timeline_end_us());
                        edits.push(Edit::VideoClipSlot {
                            clip_id: clip.id.clone(),
                            clip: Some(clip),
                        });
                    }

                    // Pull later audio clips forward when no incompatible track filter restricts them.
                    let mut shifted_audio = Vec::new();
                    for aclip in &mut working.audio_clips {
                        if target_track_filter.is_none_or(|tid| aclip.track_id == tid)
                            && aclip.timeline_start_us >= del_end
                        {
                            aclip.timeline_start_us = (aclip.timeline_start_us - del_dur).max(0);
                            shifted_audio.push(aclip.clone());
                        }
                    }
                    for aclip in shifted_audio {
                        affected_clips.insert(aclip.id.clone());
                        edits.push(Edit::AudioClipSlot {
                            clip_id: aclip.id.clone(),
                            clip: Some(aclip),
                        });
                    }

                    // Pull later subtitles forward and trim/remove subtitles inside the deleted span.
                    let mut caption_updates: Vec<(String, Option<Caption>)> = Vec::new();
                    for cap in &working.captions {
                        if cap.start_us >= del_end {
                            let mut next = cap.clone();
                            next.start_us -= del_dur;
                            next.end_us -= del_dur;
                            caption_updates.push((cap.id.clone(), Some(next)));
                        } else if cap.start_us >= del_start && cap.end_us <= del_end {
                            caption_updates.push((cap.id.clone(), None));
                        } else if cap.end_us > del_start && cap.start_us < del_end {
                            let mut next = cap.clone();
                            if cap.start_us < del_start && cap.end_us > del_end {
                                next.end_us -= del_dur;
                            } else if cap.start_us < del_start {
                                next.end_us = del_start;
                            } else {
                                next.start_us = del_start;
                                next.end_us = (cap.end_us - del_dur).max(del_start + 1);
                            }
                            if next.start_us < next.end_us {
                                caption_updates.push((cap.id.clone(), Some(next)));
                            } else {
                                caption_updates.push((cap.id.clone(), None));
                            }
                        }
                    }
                    for (cap_id, next_opt) in caption_updates {
                        match next_opt {
                            Some(next) => {
                                if let Some(slot) =
                                    working.captions.iter_mut().find(|c| c.id == cap_id)
                                {
                                    *slot = next.clone();
                                }
                                affected_subtitles.insert(cap_id.clone());
                                edits.push(Edit::CaptionSlot {
                                    caption_id: cap_id,
                                    caption: Some(next),
                                });
                            }
                            None => {
                                working.captions.retain(|c| c.id != cap_id);
                                affected_subtitles.insert(cap_id.clone());
                                edits.push(Edit::CaptionSlot {
                                    caption_id: cap_id,
                                    caption: None,
                                });
                            }
                        }
                    }
                    working.captions.sort_by_key(|c| c.start_us);
                }
            }
            "clip.set_speed" => {
                ensure_materialized_video_clips(&mut working, duration_us, &mut edits);
                let clip_id = op_val
                    .get("clip_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "clip.set_speed には clip_id が必須です"))?;
                let speed = op_val
                    .get("speed")
                    .and_then(Value::as_f64)
                    .ok_or_else(|| op_err(op_idx, "clip.set_speed には speed が必須です"))?;
                let mut updated = working
                    .video_clips
                    .iter()
                    .find(|c| c.id == clip_id)
                    .cloned()
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            format!("対象の映像クリップが見つかりません: {clip_id}"),
                        )
                    })?;
                updated.speed = speed;
                let limit =
                    if updated.source.as_os_str().is_empty() || updated.source == working.video {
                        duration_us
                    } else {
                        MAX_DURATION
                    };
                updated
                    .validate(limit)
                    .map_err(|e| op_err(op_idx, e.to_string()))?;
                if let Some(slot) = working.video_clips.iter_mut().find(|c| c.id == clip_id) {
                    *slot = updated.clone();
                }
                record_span(updated.timeline_start_us, updated.timeline_end_us());
                clip_changed = true;
                affected_clips.insert(clip_id.to_owned());
                edits.push(Edit::VideoClipSlot {
                    clip_id: clip_id.to_owned(),
                    clip: Some(updated),
                });
            }
            "clip.set_transform" => {
                ensure_materialized_video_clips(&mut working, duration_us, &mut edits);
                let clip_id = op_val
                    .get("clip_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "clip.set_transform には clip_id が必須です"))?;
                let mut updated = working
                    .video_clips
                    .iter()
                    .find(|c| c.id == clip_id)
                    .cloned()
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            format!("対象の映像クリップが見つかりません: {clip_id}"),
                        )
                    })?;
                let mut t = updated.transform;
                if let Some(v) = op_val.get("position_x").and_then(Value::as_f64) {
                    t.position_x = v;
                }
                if let Some(v) = op_val.get("position_y").and_then(Value::as_f64) {
                    t.position_y = v;
                }
                if let Some(v) = op_val.get("scale").and_then(Value::as_f64) {
                    t.scale = v;
                }
                if let Some(v) = op_val.get("crop_x").and_then(Value::as_f64) {
                    t.crop_x = v;
                }
                if let Some(v) = op_val.get("crop_y").and_then(Value::as_f64) {
                    t.crop_y = v;
                }
                if let Some(v) = op_val.get("crop_w").and_then(Value::as_f64) {
                    t.crop_w = v;
                }
                if let Some(v) = op_val.get("crop_h").and_then(Value::as_f64) {
                    t.crop_h = v;
                }
                t.validate().map_err(|e| op_err(op_idx, e.to_string()))?;
                updated.transform = t;
                if let Some(slot) = working.video_clips.iter_mut().find(|c| c.id == clip_id) {
                    *slot = updated.clone();
                }
                record_span(updated.timeline_start_us, updated.timeline_end_us());
                clip_changed = true;
                affected_clips.insert(clip_id.to_owned());
                edits.push(Edit::VideoClipSlot {
                    clip_id: clip_id.to_owned(),
                    clip: Some(updated),
                });
            }
            "audio.set_track_gain" => {
                let track_id = op_val
                    .get("track_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        op_err(op_idx, "audio.set_track_gain には track_id が必須です")
                    })?;
                let (track_index, _) = working
                    .audio
                    .iter()
                    .enumerate()
                    .find(|(_, t)| t.name == track_id)
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            format!("対象の音声トラックが見つかりません: {track_id}"),
                        )
                    })?;
                let linear_gain =
                    if let Some(gain_db) = op_val.get("gain_db").and_then(Value::as_f64) {
                        db_to_linear_gain(gain_db).map_err(|reason| op_err(op_idx, reason))?
                    } else if let Some(gain) = op_val.get("gain").and_then(Value::as_f64) {
                        if !gain.is_finite() || !(0.0..=4.0).contains(&gain) {
                            return Err(op_err(
                                op_idx,
                                format!("gain ({gain}) は 0.0〜4.0 の範囲で指定してください"),
                            ));
                        }
                        gain
                    } else {
                        return Err(op_err(
                            op_idx,
                            "audio.set_track_gain には gain_db または gain が必須です",
                        ));
                    };
                working.audio[track_index].gain = linear_gain;
                affected_tracks.insert(track_id.to_owned());
                edits.push(Edit::AudioTrackGain {
                    track_index,
                    track_name: track_id.to_owned(),
                    gain: linear_gain,
                });
            }
            "audio.set_track_offset" => {
                let track_id = op_val
                    .get("track_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        op_err(op_idx, "audio.set_track_offset には track_id が必須です")
                    })?;
                let offset_us =
                    op_val
                        .get("offset_us")
                        .and_then(Value::as_i64)
                        .ok_or_else(|| {
                            op_err(op_idx, "audio.set_track_offset には offset_us が必須です")
                        })?;
                if !(-MAX_DURATION..=MAX_DURATION).contains(&offset_us) {
                    return Err(op_err(
                        op_idx,
                        format!("offset_us ({offset_us}) が範囲外です"),
                    ));
                }
                let (track_index, _) = working
                    .audio
                    .iter()
                    .enumerate()
                    .find(|(_, t)| t.name == track_id)
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            format!("対象の音声トラックが見つかりません: {track_id}"),
                        )
                    })?;
                working.audio[track_index].offset_us = offset_us;
                affected_tracks.insert(track_id.to_owned());
                edits.push(Edit::AudioTrackOffset {
                    track_index,
                    track_name: track_id.to_owned(),
                    offset_us,
                });
            }
            "audio.set_track_mute" => {
                let track_id = op_val
                    .get("track_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        op_err(op_idx, "audio.set_track_mute には track_id が必須です")
                    })?;
                let muted = op_val
                    .get("muted")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| {
                        op_err(op_idx, "audio.set_track_mute には muted (bool) が必須です")
                    })?;
                if !working.audio.iter().any(|t| t.name == track_id) {
                    return Err(op_err(
                        op_idx,
                        format!("対象の音声トラックが見つかりません: {track_id}"),
                    ));
                }
                if muted {
                    working.muted_audio_tracks.insert(track_id.to_owned());
                } else {
                    working.muted_audio_tracks.remove(track_id);
                }
                affected_tracks.insert(track_id.to_owned());
                edits.push(Edit::AudioTrackMute {
                    track_name: track_id.to_owned(),
                    muted,
                });
            }
            "audio.set_clip_gain" => {
                let clip_id = op_val
                    .get("clip_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "audio.set_clip_gain には clip_id が必須です"))?;
                let mut updated = working
                    .audio_clips
                    .iter()
                    .find(|c| c.id == clip_id)
                    .cloned()
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            format!("対象の音声クリップが見つかりません: {clip_id}"),
                        )
                    })?;
                let linear_gain =
                    if let Some(gain_db) = op_val.get("gain_db").and_then(Value::as_f64) {
                        db_to_linear_gain(gain_db).map_err(|reason| op_err(op_idx, reason))?
                    } else if let Some(gain) = op_val.get("gain").and_then(Value::as_f64) {
                        if !gain.is_finite() || !(0.0..=4.0).contains(&gain) {
                            return Err(op_err(
                                op_idx,
                                format!("gain ({gain}) は 0.0〜4.0 の範囲で指定してください"),
                            ));
                        }
                        gain
                    } else {
                        return Err(op_err(
                            op_idx,
                            "audio.set_clip_gain には gain_db または gain が必須です",
                        ));
                    };
                updated.gain = linear_gain;
                updated
                    .validate()
                    .map_err(|e| op_err(op_idx, e.to_string()))?;
                if let Some(slot) = working.audio_clips.iter_mut().find(|c| c.id == clip_id) {
                    *slot = updated.clone();
                }
                affected_clips.insert(clip_id.to_owned());
                affected_tracks.insert(updated.track_id.clone());
                edits.push(Edit::AudioClipSlot {
                    clip_id: clip_id.to_owned(),
                    clip: Some(updated),
                });
            }
            "audio.set_clip_fade" => {
                let clip_id = op_val
                    .get("clip_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "audio.set_clip_fade には clip_id が必須です"))?;
                let mut updated = working
                    .audio_clips
                    .iter()
                    .find(|c| c.id == clip_id)
                    .cloned()
                    .ok_or_else(|| {
                        op_err(
                            op_idx,
                            format!("対象の音声クリップが見つかりません: {clip_id}"),
                        )
                    })?;
                let fade_in = op_val.get("fade_in_us").and_then(Value::as_i64);
                let fade_out = op_val.get("fade_out_us").and_then(Value::as_i64);
                if fade_in.is_none() && fade_out.is_none() {
                    return Err(op_err(
                        op_idx,
                        "audio.set_clip_fade には fade_in_us または fade_out_us が必須です",
                    ));
                }
                if let Some(v) = fade_in {
                    updated.fade_in_us = v;
                }
                if let Some(v) = fade_out {
                    updated.fade_out_us = v;
                }
                updated
                    .validate()
                    .map_err(|e| op_err(op_idx, e.to_string()))?;
                if let Some(slot) = working.audio_clips.iter_mut().find(|c| c.id == clip_id) {
                    *slot = updated.clone();
                }
                affected_clips.insert(clip_id.to_owned());
                affected_tracks.insert(updated.track_id.clone());
                edits.push(Edit::AudioClipSlot {
                    clip_id: clip_id.to_owned(),
                    clip: Some(updated),
                });
            }
            "graph.upsert_node" => {
                let node_id = op_val
                    .get("node_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| op_err(op_idx, "graph.upsert_node には node_id が必須です"))?;
                let filter = op_val
                    .get("filter")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or_else(|| op_err(op_idx, "graph.upsert_node には filter が必須です"))?;
                let kind = match op_val.get("kind").and_then(Value::as_str) {
                    Some("audio") => GraphNodeKind::Audio,
                    Some("video") => GraphNodeKind::Video,
                    Some(other) => {
                        return Err(op_err(
                            op_idx,
                            format!("不正なノード kind です: {other} (audio / video)"),
                        ));
                    }
                    None => infer_filter_kind(filter).ok_or_else(|| {
                        op_err(
                            op_idx,
                            format!("未対応または利用できない FFmpeg フィルターです: {filter}"),
                        )
                    })?,
                };
                let target_track_id = op_val
                    .get("target_track_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                let mut params = BTreeMap::new();
                if let Some(obj) = op_val.get("params").and_then(Value::as_object) {
                    for (k, v) in obj {
                        params.insert(k.clone(), v.clone());
                    }
                }
                let node = GraphNode {
                    id: node_id.to_owned(),
                    kind,
                    filter: filter.to_owned(),
                    target_track_id: target_track_id.clone(),
                    params,
                };
                let mut candidate_graph = working.processing_graph.clone();
                if let Some(slot) = candidate_graph.nodes.iter_mut().find(|n| n.id == node_id) {
                    *slot = node.clone();
                } else {
                    candidate_graph.nodes.push(node.clone());
                }
                candidate_graph
                    .validate(&working.audio, &working.video_tracks)
                    .map_err(|e| op_err(op_idx, e.to_string()))?;
                working.processing_graph = candidate_graph;
                if let Some(tid) = target_track_id {
                    affected_tracks.insert(tid);
                }
                affected_nodes.insert(node_id.to_owned());
                edits.push(Edit::GraphNodeSlot {
                    node_id: node_id.to_owned(),
                    node: Some(node),
                    detached_connections: Vec::new(),
                });
            }
            "graph.connect_nodes" => {
                let from_node_id = op_val
                    .get("from_node_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        op_err(op_idx, "graph.connect_nodes には from_node_id が必須です")
                    })?;
                let to_node_id = op_val
                    .get("to_node_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| {
                        op_err(op_idx, "graph.connect_nodes には to_node_id が必須です")
                    })?;
                let from_port = op_val
                    .get("from_port")
                    .and_then(Value::as_str)
                    .unwrap_or("out")
                    .to_owned();
                let to_port = op_val
                    .get("to_port")
                    .and_then(Value::as_str)
                    .unwrap_or("in")
                    .to_owned();
                let conn = GraphConnection {
                    from_node_id: from_node_id.to_owned(),
                    from_port,
                    to_node_id: to_node_id.to_owned(),
                    to_port,
                };
                let mut candidate_graph = working.processing_graph.clone();
                if !candidate_graph.connections.contains(&conn) {
                    candidate_graph.connections.push(conn.clone());
                }
                candidate_graph
                    .validate(&working.audio, &working.video_tracks)
                    .map_err(|e| op_err(op_idx, e.to_string()))?;
                working.processing_graph = candidate_graph;
                affected_nodes.insert(from_node_id.to_owned());
                affected_nodes.insert(to_node_id.to_owned());
                edits.push(Edit::GraphConnectionSlot {
                    connection: conn,
                    present: true,
                });
            }
            "graph.remove_node" => {
                let node_id = op_val
                    .get("node_id")
                    .and_then(Value::as_str)
                    .ok_or_else(|| op_err(op_idx, "graph.remove_node には node_id が必須です"))?;
                if !working
                    .processing_graph
                    .nodes
                    .iter()
                    .any(|n| n.id == node_id)
                {
                    return Err(op_err(
                        op_idx,
                        format!("処理グラフのノードが見つかりません: {node_id}"),
                    ));
                }
                working.processing_graph.nodes.retain(|n| n.id != node_id);
                working
                    .processing_graph
                    .connections
                    .retain(|c| c.from_node_id != node_id && c.to_node_id != node_id);
                affected_nodes.insert(node_id.to_owned());
                edits.push(Edit::GraphNodeSlot {
                    node_id: node_id.to_owned(),
                    node: None,
                    detached_connections: Vec::new(),
                });
            }
            "canvas.set_layout" => {
                let mut next = working.canvas;
                if let Some(aspect) = op_val.get("aspect_ratio").and_then(Value::as_str) {
                    next.aspect_ratio =
                        CanvasAspect::parse(aspect).map_err(|e| op_err(op_idx, e.to_string()))?;
                }
                if let Some(fit) = op_val.get("fit_mode").and_then(Value::as_str) {
                    next.fit_mode =
                        CanvasFitMode::parse(fit).map_err(|e| op_err(op_idx, e.to_string()))?;
                }
                if let Some(cx) = op_val.get("crop_x").and_then(Value::as_f64) {
                    next.crop_x = cx;
                }
                if let Some(cy) = op_val.get("crop_y").and_then(Value::as_f64) {
                    next.crop_y = cy;
                }
                if let Some(bg) = parse_rgb(op_val.get("background_color")) {
                    next.background_color = bg;
                }
                next.validate().map_err(|e| op_err(op_idx, e.to_string()))?;
                working.canvas = next;
                canvas_changed = true;
                edits.push(Edit::VideoCanvas(next));
            }
            other => {
                return Err(op_err(op_idx, format!("未対応の編集操作です: {other}")));
            }
        }
    }

    Ok(TranslatedBatch {
        edits,
        affected_subtitles,
        affected_tracks,
        affected_clips,
        affected_nodes,
        clip_changed,
        style_changed,
        canvas_changed,
        affected_range_us: min_us.zip(max_us).map(|(a, b)| [a, b]),
    })
}

fn parse_rgb(val: Option<&Value>) -> Option<[u8; 3]> {
    let arr = val?.as_array()?;
    if arr.len() != 3 {
        return None;
    }
    Some([
        arr[0].as_u64()?.try_into().ok()?,
        arr[1].as_u64()?.try_into().ok()?,
        arr[2].as_u64()?.try_into().ok()?,
    ])
}

fn parse_style_patch(op_val: &Value, op_idx: usize) -> Result<SubtitleStylePatch, ToolError> {
    let mut patch = SubtitleStylePatch::default();
    if let Some(family) = op_val.get("font_family").and_then(Value::as_str) {
        patch.font_family = Some(family.to_owned());
    }
    if let Some(size) = op_val.get("font_size").and_then(Value::as_u64) {
        patch.font_size = Some(size.min(u64::from(u16::MAX)) as u16);
    }
    if let Some(color) = parse_rgb(op_val.get("text_color")) {
        patch.text_color = Some(color);
    }
    if let Some(color) = parse_rgb(op_val.get("outline_color")) {
        patch.outline_color = Some(color);
    }
    if let Some(width) = op_val.get("outline_width").and_then(Value::as_u64) {
        patch.outline_width = Some(width.min(u64::from(u8::MAX)) as u8);
    }
    if op_val
        .get("clear_background")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        patch.clear_background = true;
    } else if let Some(bg_obj) = op_val.get("background").and_then(Value::as_object) {
        let color = parse_rgb(bg_obj.get("color"))
            .ok_or_else(|| op_err(op_idx, "background.color は [r, g, b] で指定してください"))?;
        let alpha = bg_obj
            .get("alpha")
            .and_then(Value::as_u64)
            .unwrap_or(180)
            .min(255) as u8;
        patch.background = Some(SubtitleBackground { color, alpha });
    } else if let Some(color) = parse_rgb(op_val.get("background_color")) {
        let alpha = op_val
            .get("background_alpha")
            .and_then(Value::as_u64)
            .unwrap_or(180)
            .min(255) as u8;
        patch.background = Some(SubtitleBackground { color, alpha });
    }
    if let Some(align) = op_val.get("alignment").and_then(Value::as_u64) {
        patch.alignment = Some(align.min(u64::from(u8::MAX)) as u8);
    }
    Ok(patch)
}

#[cfg(test)]
mod tests {
    use super::*;
    use meditor_core::{
        human_review::HumanReviewController,
        project::{SECOND, Track},
        proposal::{EditingSession, McpProposalService, ProposeEditsRequest, VerificationStatus},
    };

    fn sample_session() -> EditingSession {
        let mut project = Project::new(
            "video.mp4".into(),
            vec![Track {
                path: "voice.wav".into(),
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )
        .unwrap();
        project.captions.push(Caption {
            id: "sub_01".into(),
            start_us: 200_000,
            end_us: 1_200_000,
            speaker: "話者A".into(),
            text: "前半".into(),
        });
        project.captions.push(Caption {
            id: "sub_02".into(),
            start_us: 3_200_000,
            end_us: 4_500_000,
            speaker: "話者A".into(),
            text: "後半".into(),
        });
        EditingSession::new(project, 10 * SECOND)
    }

    #[test]
    fn multi_clip_split_ripple_delete_graph_canvas_and_scoped_style_apply_atomically() {
        let mut session = sample_session();
        let ops = vec![
            json!({ "op": "clip.add", "clip_id": "c1", "source_start_us": 0, "source_end_us": 1_500_000, "timeline_start_us": 0 }),
            json!({ "op": "clip.add", "clip_id": "c_silence", "source_start_us": 1_500_000, "source_end_us": 3_000_000, "timeline_start_us": 1_500_000 }),
            json!({ "op": "clip.add", "clip_id": "c2", "source_start_us": 3_000_000, "source_end_us": 5_000_000, "timeline_start_us": 3_000_000 }),
            json!({ "op": "clip.delete", "clip_id": "c_silence", "ripple": true }),
            json!({ "op": "clip.set_speed", "clip_id": "c2", "speed": 2.0 }),
            json!({ "op": "clip.set_transform", "clip_id": "c1", "scale": 1.1, "crop_x": 0.1, "crop_w": 0.8 }),
            json!({ "op": "audio.set_track_offset", "track_id": "voice", "offset_us": 50_000 }),
            json!({ "op": "audio.set_track_mute", "track_id": "voice", "muted": false }),
            json!({ "op": "clip.add", "media_kind": "audio", "clip_id": "ac1", "track_id": "voice", "source_start_us": 0, "source_end_us": 2_000_000, "timeline_start_us": 0 }),
            json!({ "op": "audio.set_clip_gain", "clip_id": "ac1", "gain_db": -3.0 }),
            json!({ "op": "audio.set_clip_fade", "clip_id": "ac1", "fade_in_us": 100_000, "fade_out_us": 200_000 }),
            json!({ "op": "graph.upsert_node", "node_id": "hp", "filter": "highpass", "target_track_id": "voice", "params": { "f": 80 } }),
            json!({ "op": "graph.upsert_node", "node_id": "lim", "filter": "alimiter", "target_track_id": "voice", "params": { "limit": -1.0, "level": false } }),
            json!({ "op": "graph.connect_nodes", "from_node_id": "hp", "to_node_id": "lim" }),
            json!({ "op": "canvas.set_layout", "aspect_ratio": "9:16", "fit_mode": "cover", "crop_x": 0.4, "crop_y": 0.5, "background_color": [10, 20, 30] }),
            json!({ "op": "subtitle.set_style", "scope": "speaker", "speaker": "話者A", "text_color": [255, 255, 0], "background_color": [0, 0, 0], "background_alpha": 180 }),
        ];
        let batch = translate_operations(session.project(), session.duration_us(), &ops).unwrap();

        let pid = {
            let mut mcp = McpProposalService::new(&mut session);
            let rev = mcp.current_revision().number;
            let digests = mcp.expected_digests_for(&[], &[]);
            let pid = mcp
                .propose_edits(ProposeEditsRequest {
                    base_revision: rev,
                    expected_digests: digests,
                    summary: "v3 編集束".into(),
                    rationale: "テスト".into(),
                    annotation_ids: Vec::new(),
                    operations: batch.edits,
                })
                .unwrap()
                .id
                .clone();
            let ev = mcp
                .record_verification(&pid, VerificationStatus::Pass, Vec::new(), Vec::new())
                .unwrap()
                .id
                .clone();
            mcp.submit_proposal_for_review(&pid, &ev, "ok", Vec::new())
                .unwrap();
            pid
        };
        HumanReviewController::new(&mut session)
            .accept_proposal(&pid)
            .unwrap();

        let p = session.project();
        assert_eq!(p.video_clips.len(), 2);
        assert_eq!(p.video_clips[0].id, "c1");
        assert_eq!(p.video_clips[1].id, "c2");
        assert_eq!(p.video_clips[1].timeline_start_us, 1_500_000);
        assert_eq!(p.video_clips[1].timeline_duration_us(), 1_000_000);
        // sub_02 was at 3.2s..4.5s, pulled forward by 1.5s to 1.7s..3.0s!
        let sub2 = p.captions.iter().find(|c| c.id == "sub_02").unwrap();
        assert_eq!(sub2.start_us, 1_700_000);
        assert_eq!(sub2.end_us, 3_000_000);
        assert_eq!(p.canvas.aspect_ratio, CanvasAspect::Portrait9x16);
        assert_eq!(p.processing_graph.nodes.len(), 2);
        assert_eq!(p.processing_graph.connections.len(), 1);
        assert_eq!(p.resolve_caption_style(sub2).text_color, [255, 255, 0]);
    }

    #[test]
    fn rejects_mismatched_graph_port_types_atomically() {
        let session = sample_session();
        let ops = vec![
            json!({ "op": "graph.upsert_node", "node_id": "a1", "filter": "alimiter", "target_track_id": "voice" }),
            json!({ "op": "graph.upsert_node", "node_id": "v1", "filter": "eq", "target_track_id": "video_main" }),
            json!({ "op": "graph.connect_nodes", "from_node_id": "a1", "to_node_id": "v1" }),
        ];
        let err = translate_operations(session.project(), session.duration_us(), &ops)
            .err()
            .unwrap();
        assert_eq!(err.code, "VALIDATION_FAILED");
        assert_eq!(err.details["operation_index"], json!(2));
    }
}
