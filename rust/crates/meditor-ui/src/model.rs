//! Pure UI state model, selection math, annotation context assembly,
//! proposal diff formatting, and fine-adjust edit computation.

use crate::{
    client::{
        AnnotationEntryDto, ClippingSpanDto, EvidenceCheckDto, ExportJobDto, LoudnessMetricsDto,
        ProposalChangeDto, ProposalDetailDto, SubtitleEntryDto, TargetSpec, TrackMetaDto,
        WaveformBinDto,
    },
    frame::DecodedFrame,
};
use anyhow::{Result, bail, ensure};
use meditor_core::{
    SeekController,
    history::Edit,
    project::MAX_DURATION,
    proposal::{AnnotationTarget, ProposalStatus, VerificationStatus, db_to_linear_gain},
};
use serde_json::{Value, json};

pub const MIN_WAVEFORM_SELECTION_US: i64 = 50_000;
pub const NUDGE_SMALL_US: i64 = 50_000;
pub const NUDGE_LARGE_US: i64 = 100_000;
pub const GAIN_NUDGE_DB: f64 = 0.5;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ConnectionStatus {
    Disconnected(String),
    Connected,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RightTab {
    Proposals,
    Annotations,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewTarget {
    Committed,
    Proposal(String),
}

impl PreviewTarget {
    pub fn as_target_spec(&self) -> TargetSpec {
        match self {
            Self::Committed => TargetSpec::Committed,
            Self::Proposal(id) => TargetSpec::Proposal(id.clone()),
        }
    }

    pub fn is_proposal(&self) -> bool {
        matches!(self, Self::Proposal(_))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Selection {
    None,
    Subtitle {
        subtitle_id: String,
    },
    WaveformSpan {
        track_id: String,
        start_us: i64,
        end_us: i64,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct CaptionItem {
    pub row: usize,
    pub id: String,
    pub speaker: String,
    pub text: String,
    pub start_us: i64,
    pub end_us: i64,
    pub source_start_us: i64,
    pub source_end_us: i64,
    pub style: Value,
}

impl CaptionItem {
    pub fn from_dto(index: usize, dto: SubtitleEntryDto) -> Self {
        Self {
            row: dto.row.unwrap_or(index),
            id: dto.id,
            speaker: dto.speaker,
            text: dto.text,
            start_us: dto.start_us,
            end_us: dto.end_us,
            source_start_us: dto.source_start_us,
            source_end_us: dto.source_end_us,
            style: dto.style,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WaveformBinItem {
    pub offset_us: i64,
    pub rms_dbfs: f64,
    pub peak_dbfs: f64,
}

impl From<WaveformBinDto> for WaveformBinItem {
    fn from(dto: WaveformBinDto) -> Self {
        Self {
            offset_us: dto.offset_us,
            rms_dbfs: dto.rms_dbfs,
            peak_dbfs: dto.peak_dbfs,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct ClippingSpanItem {
    pub start_us: i64,
    pub end_us: i64,
    pub max_dbtp: f64,
}

impl From<ClippingSpanDto> for ClippingSpanItem {
    fn from(dto: ClippingSpanDto) -> Self {
        Self {
            start_us: dto.start_us,
            end_us: dto.end_us,
            max_dbtp: dto.max_dbtp,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AudioTrackItem {
    pub index: usize,
    pub track_id: String,
    pub offset_us: i64,
    pub gain: f64,
    pub gain_db: f64,
    pub bins: Vec<WaveformBinItem>,
    pub clipping_spans: Vec<ClippingSpanItem>,
}

impl AudioTrackItem {
    pub fn from_meta(meta: TrackMetaDto) -> Self {
        Self {
            index: meta.index,
            track_id: meta.track_id,
            offset_us: meta.offset_us,
            gain: meta.gain,
            gain_db: meta.gain_db,
            bins: Vec::new(),
            clipping_spans: Vec::new(),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleAttachedContext {
    pub revision: u64,
    pub subtitle_id: String,
    pub speaker: String,
    pub start_us: i64,
    pub end_us: i64,
    pub text: String,
    pub nearest_speech_onset_us: Option<i64>,
    pub onset_delta_us: Option<i64>,
    pub alignment_note: Option<String>,
    pub style: Value,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WaveformAttachedContext {
    pub revision: u64,
    pub track_id: String,
    pub start_us: i64,
    pub end_us: i64,
    pub gain_db: f64,
    pub offset_us: i64,
    pub integrated_lufs: f64,
    pub true_peak_dbtp: f64,
    pub clipping_spans: Vec<ClippingSpanItem>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum AttachedContextView {
    Subtitle(SubtitleAttachedContext),
    WaveformSpan(WaveformAttachedContext),
}

impl AttachedContextView {
    pub fn target(&self) -> AnnotationTarget {
        match self {
            Self::Subtitle(s) => AnnotationTarget::Subtitle {
                subtitle_id: s.subtitle_id.clone(),
            },
            Self::WaveformSpan(w) => AnnotationTarget::WaveformSpan {
                track_id: w.track_id.clone(),
                start_us: w.start_us,
                end_us: w.end_us,
            },
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Subtitle(s) => json!({
                "revision": s.revision,
                "subtitle_id": s.subtitle_id,
                "speaker": s.speaker,
                "range_us": [s.start_us, s.end_us],
                "text": s.text,
                "nearest_speech_onset_us": s.nearest_speech_onset_us,
                "onset_delta_us": s.onset_delta_us,
                "alignment_note": s.alignment_note,
                "subtitle_style": s.style,
            }),
            Self::WaveformSpan(w) => json!({
                "revision": w.revision,
                "track_id": w.track_id,
                "range_us": [w.start_us, w.end_us],
                "gain_db": w.gain_db,
                "offset_us": w.offset_us,
                "integrated_lufs": w.integrated_lufs,
                "true_peak_dbtp": w.true_peak_dbtp,
                "clipping_spans": w.clipping_spans.iter().map(|c| {
                    json!({
                        "start_us": c.start_us,
                        "end_us": c.end_us,
                        "max_dbtp": c.max_dbtp,
                    })
                }).collect::<Vec<_>>(),
            }),
        }
    }

    pub fn summary_lines(&self) -> Vec<String> {
        match self {
            Self::Subtitle(s) => {
                let mut lines = vec![
                    format!("字幕 ID: {} ({})", s.subtitle_id, s.speaker),
                    format!(
                        "現在区間: {} - {}",
                        format_seconds(s.start_us),
                        format_seconds(s.end_us)
                    ),
                    format!("本文: {}", s.text),
                ];
                if let Some(delta) = s.onset_delta_us {
                    let delta_ms = delta / 1_000;
                    let onset = s
                        .nearest_speech_onset_us
                        .map(format_seconds)
                        .unwrap_or_else(|| "-".to_owned());
                    lines.push(format!("発話立ち上がり: {onset} (ズレ: {delta_ms:+}ms)"));
                } else {
                    lines.push("発話立ち上がり: 未検出".to_owned());
                }
                lines
            }
            Self::WaveformSpan(w) => {
                let mut lines = vec![
                    format!(
                        "トラック: {} ({} - {})",
                        w.track_id,
                        format_seconds(w.start_us),
                        format_seconds(w.end_us)
                    ),
                    format!(
                        "Gain: {:+.1} dB / Offset: {:+}ms",
                        w.gain_db,
                        w.offset_us / 1_000
                    ),
                    format!(
                        "LUFS: {:.2} / True Peak: {:+.2} dBTP (超過 {} 件)",
                        w.integrated_lufs,
                        w.true_peak_dbtp,
                        w.clipping_spans.len()
                    ),
                ];
                if let Some(first) = w.clipping_spans.first() {
                    lines.push(format!(
                        "最大超過例: {} - {} ({:+.2} dBTP)",
                        format_seconds(first.start_us),
                        format_seconds(first.end_us),
                        first.max_dbtp
                    ));
                }
                lines
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalChangeView {
    pub operation_index: usize,
    pub kind: String,
    pub target_label: String,
    pub target_timestamp_us: i64,
    pub diff_text: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EvidenceCheckView {
    pub kind: String,
    pub badge: String,
    pub detail: String,
    pub metric_diffs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProposalReviewView {
    pub proposal_id: String,
    pub status: ProposalStatus,
    pub base_revision: u64,
    pub summary: String,
    pub rationale: String,
    pub review_note: String,
    pub overall_badge: String,
    pub focus_timestamps_us: Vec<i64>,
    pub changes: Vec<ProposalChangeView>,
    pub evidence_checks: Vec<EvidenceCheckView>,
}

impl ProposalReviewView {
    pub fn from_dto(dto: ProposalDetailDto) -> Self {
        let overall_badge = dto
            .evidence
            .as_ref()
            .map(|ev| verification_badge(ev.overall_status).to_owned())
            .unwrap_or_else(|| "UNVERIFIED".to_owned());
        let changes = dto
            .changes
            .into_iter()
            .map(format_proposal_change)
            .collect();
        let evidence_checks = dto
            .evidence
            .map(|ev| {
                ev.results
                    .into_iter()
                    .map(|check| {
                        let metric_diffs = format_evidence_metrics_diff(&check);
                        EvidenceCheckView {
                            kind: check.kind,
                            badge: verification_badge(check.status).to_owned(),
                            detail: check.detail,
                            metric_diffs,
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        Self {
            proposal_id: dto.proposal_id,
            status: dto.status,
            base_revision: dto.base_revision,
            summary: dto.summary,
            rationale: dto.rationale,
            review_note: dto.review_note.unwrap_or_default(),
            overall_badge,
            focus_timestamps_us: dto.focus_timestamps_us,
            changes,
            evidence_checks,
        }
    }
}

#[derive(Debug)]
pub struct UiState {
    pub connection: ConnectionStatus,
    pub project_id: String,
    pub project_name: String,
    pub revision: u64,
    pub state_digest: String,
    pub timeline_duration_us: i64,
    pub fps: f64,
    pub video_width: u32,
    pub video_height: u32,
    pub captions_use_source_time: bool,
    pub clip_source_start_us: i64,
    pub playhead_us: i64,
    pub is_playing: bool,
    pub preview_target: PreviewTarget,
    pub seek_controller: SeekController,
    pub current_frame: Option<DecodedFrame>,
    pub active_caption_text: String,
    pub active_subtitle_ids: Vec<String>,
    pub captions: Vec<CaptionItem>,
    pub tracks: Vec<AudioTrackItem>,
    pub selection: Selection,
    pub annotation_context: Option<AttachedContextView>,
    pub annotation_comment: String,
    pub open_annotations: Vec<AnnotationEntryDto>,
    pub last_request_context_text: String,
    pub active_right_tab: RightTab,
    pub proposals: Vec<ProposalReviewView>,
    pub selected_proposal_id: Option<String>,
    pub export_jobs: Vec<ExportJobDto>,
    pub reject_reason: String,
    pub status_message: String,
    pub error_message: Option<String>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            connection: ConnectionStatus::Disconnected("meditord に未接続です".to_owned()),
            project_id: String::new(),
            project_name: "プロジェクト未接続".to_owned(),
            revision: 0,
            state_digest: String::new(),
            timeline_duration_us: 0,
            fps: 30.0,
            video_width: 640,
            video_height: 360,
            captions_use_source_time: false,
            clip_source_start_us: 0,
            playhead_us: 0,
            is_playing: false,
            preview_target: PreviewTarget::Committed,
            seek_controller: SeekController::default(),
            current_frame: None,
            active_caption_text: String::new(),
            active_subtitle_ids: Vec::new(),
            captions: Vec::new(),
            tracks: Vec::new(),
            selection: Selection::None,
            annotation_context: None,
            annotation_comment: String::new(),
            open_annotations: Vec::new(),
            last_request_context_text: String::new(),
            active_right_tab: RightTab::Proposals,
            proposals: Vec::new(),
            selected_proposal_id: None,
            export_jobs: Vec::new(),
            reject_reason: String::new(),
            status_message: String::new(),
            error_message: None,
        }
    }
}

impl UiState {
    pub fn pending_proposal_count(&self) -> usize {
        self.proposals
            .iter()
            .filter(|p| p.status == ProposalStatus::PendingReview)
            .count()
    }

    pub fn open_annotation_count(&self) -> usize {
        self.open_annotations.len()
    }

    pub fn selected_caption(&self) -> Option<&CaptionItem> {
        match &self.selection {
            Selection::Subtitle { subtitle_id } => {
                self.captions.iter().find(|c| c.id == *subtitle_id)
            }
            _ => None,
        }
    }

    pub fn selected_track(&self) -> Option<&AudioTrackItem> {
        match &self.selection {
            Selection::WaveformSpan { track_id, .. } => {
                self.tracks.iter().find(|t| t.track_id == *track_id)
            }
            _ => None,
        }
    }

    pub fn selected_proposal(&self) -> Option<&ProposalReviewView> {
        let id = self.selected_proposal_id.as_deref()?;
        self.proposals.iter().find(|p| p.proposal_id == id)
    }

    pub fn refresh_active_captions(&mut self) {
        let active = active_captions_at(&self.captions, self.playhead_us);
        self.active_subtitle_ids = active.iter().map(|c| c.id.clone()).collect();
        self.active_caption_text = active
            .iter()
            .map(|c| c.text.as_str())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n");
    }
}

pub fn frame_duration_us(fps: f64) -> i64 {
    if !fps.is_finite() || fps <= 0.0 {
        return 33_333;
    }
    (1_000_000.0 / fps).round().max(1.0) as i64
}

pub fn clamp_playhead_us(us: i64, duration_us: i64) -> i64 {
    let max_us = duration_us.max(0);
    us.clamp(0, max_us)
}

pub fn step_playhead_us(current_us: i64, delta_frames: i64, fps: f64, duration_us: i64) -> i64 {
    let step = frame_duration_us(fps).saturating_mul(delta_frames);
    clamp_playhead_us(current_us.saturating_add(step), duration_us)
}

pub fn active_captions_at(captions: &[CaptionItem], playhead_us: i64) -> Vec<&CaptionItem> {
    captions
        .iter()
        .filter(|c| c.start_us <= playhead_us && playhead_us < c.end_us)
        .collect()
}

pub fn normalize_drag_range(
    anchor_us: i64,
    current_us: i64,
    duration_us: i64,
    min_span_us: i64,
) -> [i64; 2] {
    let max_us = duration_us.max(1);
    let min_span = min_span_us.max(1).min(max_us);
    let a = anchor_us.clamp(0, max_us);
    let b = current_us.clamp(0, max_us);
    let mut start = a.min(b);
    let mut end = a.max(b);
    if end - start < min_span {
        end = (start + min_span).min(max_us);
        if end - start < min_span {
            start = (end - min_span).max(0);
        }
    }
    [start, end]
}

pub fn assemble_subtitle_context(
    revision: u64,
    caption: &CaptionItem,
    nearest_speech_onset_us: Option<i64>,
    onset_delta_us: Option<i64>,
    alignment_note: Option<String>,
) -> SubtitleAttachedContext {
    SubtitleAttachedContext {
        revision,
        subtitle_id: caption.id.clone(),
        speaker: caption.speaker.clone(),
        start_us: caption.start_us,
        end_us: caption.end_us,
        text: caption.text.clone(),
        nearest_speech_onset_us,
        onset_delta_us,
        alignment_note,
        style: caption.style.clone(),
    }
}

pub fn assemble_waveform_context(
    revision: u64,
    track: &AudioTrackItem,
    range_us: [i64; 2],
    loudness: &LoudnessMetricsDto,
) -> WaveformAttachedContext {
    WaveformAttachedContext {
        revision,
        track_id: track.track_id.clone(),
        start_us: range_us[0],
        end_us: range_us[1],
        gain_db: track.gain_db,
        offset_us: track.offset_us,
        integrated_lufs: loudness.integrated_lufs,
        true_peak_dbtp: loudness.true_peak_dbtp,
        clipping_spans: loudness
            .clipping_spans
            .iter()
            .cloned()
            .map(ClippingSpanItem::from)
            .collect(),
    }
}

pub fn format_request_context(
    annotation_id: Option<&str>,
    comment: &str,
    context: &AttachedContextView,
) -> String {
    let mut lines = Vec::new();
    match annotation_id {
        Some(id) if !id.is_empty() => lines.push(format!("[注釈依頼 {id}]")),
        _ => lines.push("[注釈依頼 (未登録プレビュー)]".to_owned()),
    }
    if !comment.trim().is_empty() {
        lines.push(format!("依頼内容: {}", comment.trim()));
    }
    lines.push(format!(
        "参照版: Rev {}",
        match context {
            AttachedContextView::Subtitle(s) => s.revision,
            AttachedContextView::WaveformSpan(w) => w.revision,
        }
    ));
    for line in context.summary_lines() {
        lines.push(format!("- {line}"));
    }
    lines.join("\n")
}

pub fn compute_caption_timing_edit(
    caption: &CaptionItem,
    captions_use_source_time: bool,
    start_delta_us: i64,
    end_delta_us: i64,
    max_duration_us: i64,
) -> Result<Edit> {
    let (base_start, base_end) = if captions_use_source_time {
        (caption.source_start_us, caption.source_end_us)
    } else {
        (caption.start_us, caption.end_us)
    };
    let limit = max_duration_us.clamp(1, MAX_DURATION);
    let new_start = base_start.saturating_add(start_delta_us).max(0);
    let new_end = base_end.saturating_add(end_delta_us).min(limit);
    ensure!(
        new_start < new_end,
        "字幕の開始時刻 ({}) は終了時刻 ({}) より前である必要があります",
        format_seconds(new_start),
        format_seconds(new_end)
    );
    Ok(Edit::CaptionTiming {
        row: caption.row,
        id: caption.id.clone(),
        start_us: new_start,
        end_us: new_end,
    })
}

pub fn compute_caption_text_edit(caption: &CaptionItem, new_text: &str) -> Result<Edit> {
    let trimmed = new_text.trim();
    ensure!(!trimmed.is_empty(), "字幕本文は空にできません");
    Ok(Edit::Caption {
        row: caption.row,
        id: caption.id.clone(),
        speaker: caption.speaker.clone(),
        text: trimmed.to_owned(),
    })
}

pub fn compute_track_gain_edit(track: &AudioTrackItem, delta_db: f64) -> Result<Edit> {
    let next_db = (track.gain_db + delta_db).clamp(-96.0, 12.0);
    let linear = db_to_linear_gain(next_db).map_err(|msg| anyhow::anyhow!(msg))?;
    if !linear.is_finite() {
        bail!("計算されたゲインが無効です");
    }
    Ok(Edit::AudioTrackGain {
        track_index: track.index,
        track_name: track.track_id.clone(),
        gain: linear,
    })
}

pub fn verification_badge(status: VerificationStatus) -> &'static str {
    match status {
        VerificationStatus::Pass => "PASS",
        VerificationStatus::Warn => "WARN",
        VerificationStatus::Fail => "FAIL",
    }
}

pub fn format_proposal_change(change: ProposalChangeDto) -> ProposalChangeView {
    ProposalChangeView {
        operation_index: change.operation_index,
        kind: change.kind,
        target_label: change.target_label,
        target_timestamp_us: change.target_timestamp_us,
        diff_text: format!("{} -> {}", change.before, change.after),
    }
}

pub fn format_evidence_metrics_diff(check: &EvidenceCheckDto) -> Vec<String> {
    let mut diffs = Vec::new();
    let m = &check.metrics;
    if let (Some(before), Some(after)) = (
        m.get("before_integrated_lufs"),
        m.get("after_integrated_lufs"),
    ) {
        diffs.push(format!("LUFS: {before:.2} -> {after:.2}"));
    }
    if let (Some(before), Some(after)) = (
        m.get("before_true_peak_dbtp"),
        m.get("after_true_peak_dbtp"),
    ) {
        diffs.push(format!("True Peak: {before:+.2} -> {after:+.2} dBTP"));
    }
    if let (Some(before), Some(after)) = (
        m.get("before_clipping_count"),
        m.get("after_clipping_count"),
    ) {
        diffs.push(format!(
            "クリッピング: {} -> {} 件",
            *before as i64, *after as i64
        ));
    }
    for (key, before) in m {
        if let Some(rest) = key.strip_prefix("before_")
            && let Some(sub_id) = rest.strip_suffix("_onset_delta_ms")
            && let Some(after) = m.get(&format!("after_{rest}"))
        {
            diffs.push(format!(
                "{sub_id} 開始ズレ: {:+}ms -> {:+}ms",
                *before as i64, *after as i64
            ));
        }
    }
    if let (Some(before), Some(after)) = (m.get("before_issue_count"), m.get("after_issue_count")) {
        diffs.push(format!(
            "レイアウト問題: {} -> {} 件",
            *before as i64, *after as i64
        ));
    }
    diffs
}

pub fn format_seconds(us: i64) -> String {
    format!("{:.2}s", us as f64 / 1_000_000.0)
}

pub fn format_timecode(us: i64) -> String {
    let clamped = us.max(0);
    let total_centis = clamped / 10_000;
    let centis = total_centis % 100;
    let total_secs = total_centis / 100;
    let secs = total_secs % 60;
    let mins = total_secs / 60;
    format!("{mins:02}:{secs:02}.{centis:02}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;

    fn sample_caption() -> CaptionItem {
        CaptionItem {
            row: 2,
            id: "sub_104".into(),
            speaker: "話者A".into(),
            text: "ここ絶対避けられないやつだ！".into(),
            start_us: 12_220_000,
            end_us: 13_980_000,
            source_start_us: 42_220_000,
            source_end_us: 43_980_000,
            style: json!({ "font_size": 36 }),
        }
    }

    fn sample_track() -> AudioTrackItem {
        AudioTrackItem {
            index: 0,
            track_id: "track_voice_a".into(),
            offset_us: 120_000,
            gain: 1.0,
            gain_db: 0.0,
            bins: Vec::new(),
            clipping_spans: Vec::new(),
        }
    }

    #[test]
    fn frame_stepping_uses_fps_and_clamps_to_timeline_bounds() {
        assert_eq!(frame_duration_us(30.0), 33_333);
        assert_eq!(frame_duration_us(60.0), 16_667);
        assert_eq!(frame_duration_us(0.0), 33_333);

        assert_eq!(step_playhead_us(0, -1, 30.0, 4_000_000), 0);
        assert_eq!(step_playhead_us(0, 1, 30.0, 4_000_000), 33_333);
        assert_eq!(step_playhead_us(3_990_000, 1, 30.0, 4_000_000), 4_000_000);
    }

    #[test]
    fn active_captions_follow_half_open_interval_convention() {
        let cap = sample_caption();
        assert!(active_captions_at(std::slice::from_ref(&cap), 12_219_999).is_empty());
        assert_eq!(
            active_captions_at(std::slice::from_ref(&cap), 12_220_000).len(),
            1
        );
        assert_eq!(
            active_captions_at(std::slice::from_ref(&cap), 13_979_999).len(),
            1
        );
        assert!(active_captions_at(std::slice::from_ref(&cap), 13_980_000).is_empty());
    }

    #[test]
    fn waveform_drag_range_normalizes_reverse_drag_and_enforces_minimum_span() {
        assert_eq!(
            normalize_drag_range(3_000_000, 1_500_000, 4_000_000, 50_000),
            [1_500_000, 3_000_000]
        );
        assert_eq!(
            normalize_drag_range(3_990_000, 3_995_000, 4_000_000, 50_000),
            [3_950_000, 4_000_000]
        );
    }

    #[test]
    fn subtitle_and_waveform_context_assembly_and_request_text_include_required_fields() {
        let cap = sample_caption();
        let sub_ctx = AttachedContextView::Subtitle(assemble_subtitle_context(
            14,
            &cap,
            Some(12_540_000),
            Some(-320_000),
            Some("字幕開始が発話立ち上がりより 320ms 早い".into()),
        ));
        let sub_json = sub_ctx.to_json();
        assert_eq!(sub_json["subtitle_id"], "sub_104");
        assert_eq!(sub_json["speaker"], "話者A");
        assert_eq!(sub_json["onset_delta_us"], -320_000);

        let sub_text = format_request_context(Some("ann_007"), "開始が早い", &sub_ctx);
        assert!(sub_text.contains("ann_007"));
        assert!(sub_text.contains("sub_104"));
        assert!(sub_text.contains("-320ms"));
        assert!(sub_text.contains("開始が早い"));

        let track = sample_track();
        let loudness = LoudnessMetricsDto {
            integrated_lufs: -12.1,
            true_peak_dbtp: 0.6,
            sample_peak_dbfs: 0.0,
            noise_floor_dbfs: -60.0,
            clipping_spans: vec![ClippingSpanDto {
                start_us: 12_620_000,
                end_us: 12_890_000,
                max_dbtp: 0.6,
            }],
        };
        let wave_ctx = AttachedContextView::WaveformSpan(assemble_waveform_context(
            14,
            &track,
            [12_500_000, 13_600_000],
            &loudness,
        ));
        let wave_json = wave_ctx.to_json();
        assert_eq!(wave_json["track_id"], "track_voice_a");
        assert_eq!(wave_json["integrated_lufs"], -12.1);
        assert_eq!(wave_json["true_peak_dbtp"], 0.6);
        assert_eq!(wave_json["clipping_spans"].as_array().unwrap().len(), 1);

        let wave_text = format_request_context(Some("ann_008"), "声が割れている", &wave_ctx);
        assert!(wave_text.contains("ann_008"));
        assert!(wave_text.contains("track_voice_a"));
        assert!(wave_text.contains("-12.10"));
        assert!(wave_text.contains("+0.60 dBTP"));
    }

    #[test]
    fn fine_adjust_edit_computation_handles_source_basis_and_validation() {
        let cap = sample_caption();
        let tl_edit =
            compute_caption_timing_edit(&cap, false, NUDGE_LARGE_US, 0, 60_000_000).unwrap();
        assert_eq!(
            tl_edit,
            Edit::CaptionTiming {
                row: 2,
                id: "sub_104".into(),
                start_us: 12_320_000,
                end_us: 13_980_000,
            }
        );

        let src_edit =
            compute_caption_timing_edit(&cap, true, -NUDGE_SMALL_US, NUDGE_SMALL_US, 60_000_000)
                .unwrap();
        assert_eq!(
            src_edit,
            Edit::CaptionTiming {
                row: 2,
                id: "sub_104".into(),
                start_us: 42_170_000,
                end_us: 44_030_000,
            }
        );

        assert!(compute_caption_timing_edit(&cap, false, 2_000_000, 0, 60_000_000).is_err());

        let text_edit = compute_caption_text_edit(&cap, "  修正後テキスト ").unwrap();
        assert_eq!(
            text_edit,
            Edit::Caption {
                row: 2,
                id: "sub_104".into(),
                speaker: "話者A".into(),
                text: "修正後テキスト".into(),
            }
        );
        assert!(compute_caption_text_edit(&cap, "   ").is_err());

        let track = sample_track();
        let gain_edit = compute_track_gain_edit(&track, -GAIN_NUDGE_DB).unwrap();
        match gain_edit {
            Edit::AudioTrackGain {
                track_index,
                track_name,
                gain,
            } => {
                assert_eq!(track_index, 0);
                assert_eq!(track_name, "track_voice_a");
                assert!((gain - db_to_linear_gain(-0.5).unwrap()).abs() < 1e-9);
            }
            other => panic!("unexpected edit: {other:?}"),
        }
    }

    #[test]
    fn evidence_metric_formatter_renders_before_after_numeric_diffs() {
        let mut metrics = BTreeMap::new();
        metrics.insert("before_integrated_lufs".into(), -11.4);
        metrics.insert("after_integrated_lufs".into(), -13.6);
        metrics.insert("before_true_peak_dbtp".into(), 0.6);
        metrics.insert("after_true_peak_dbtp".into(), -1.05);
        metrics.insert("before_clipping_count".into(), 2.0);
        metrics.insert("after_clipping_count".into(), 0.0);
        metrics.insert("before_sub_104_onset_delta_ms".into(), -320.0);
        metrics.insert("after_sub_104_onset_delta_ms".into(), -20.0);

        let check = EvidenceCheckDto {
            kind: "loudness_target".into(),
            status: VerificationStatus::Pass,
            detail: "ok".into(),
            metrics,
        };
        let diffs = format_evidence_metrics_diff(&check);
        assert!(diffs.iter().any(|d| d == "LUFS: -11.40 -> -13.60"));
        assert!(diffs.iter().any(|d| d == "True Peak: +0.60 -> -1.05 dBTP"));
        assert!(diffs.iter().any(|d| d == "クリッピング: 2 -> 0 件"));
        assert!(
            diffs
                .iter()
                .any(|d| d == "sub_104 開始ズレ: -320ms -> -20ms")
        );
        assert_eq!(format_timecode(12_520_000), "00:12.52");
    }
}
