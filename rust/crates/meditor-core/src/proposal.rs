//! Staged edit proposals and the MCP-facing proposal service.
//!
//! [`McpProposalService`] omits accept and reject operations; only
//! [`crate::human_review::HumanReviewController`] commits a proposal to a [`Revision`].

use crate::{
    export::{ExportSettings, ExportSnapshot},
    history::{
        Edit, EditHistory, EditTarget, HistoryEntry, ImpactedDescendant, RollbackAnalysis,
        RollbackPolicy,
    },
    project::{
        AudioClip, Caption, ClipRange, ProcessingGraph, Project, ProxyMetadata, Track, VideoCanvas,
        VideoClip, VideoTrack,
    },
    sha256::sha256_prefixed,
    subtitle_style::{SubtitleStyle, SubtitleStylePatch},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fmt,
    path::PathBuf,
};

/// Project-level disclosure controls enforced by the MCP layer (DESIGN.md R6).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DataDisclosurePolicy {
    pub allow_video_frames: bool,
    pub allow_audio_metrics: bool,
    pub allow_transcription: bool,
}

impl Default for DataDisclosurePolicy {
    fn default() -> Self {
        Self {
            allow_video_frames: true,
            allow_audio_metrics: true,
            allow_transcription: true,
        }
    }
}

/// Accepts `-96.0..=12.0` dB so the resulting linear factor stays within `Project::validate`'s
/// `0.0..=4.0` range.
pub fn db_to_linear_gain(gain_db: f64) -> Result<f64, String> {
    if !gain_db.is_finite() || !(-96.0..=12.0).contains(&gain_db) {
        return Err(format!(
            "gain_db ({gain_db}) は -96.0〜12.0 dB の範囲で指定してください"
        ));
    }
    let linear = 10_f64.powf(gain_db / 20.0);
    if !linear.is_finite() || !(0.0..=4.0).contains(&linear) {
        return Err(format!("gain_db ({gain_db}) を線形ゲインへ変換できません"));
    }
    Ok(linear)
}

/// Clamps non-finite and near-zero gains to `-96.0` dB so the result is finite and JSON-safe.
pub fn linear_gain_to_db(gain: f64) -> f64 {
    if !gain.is_finite() || gain <= 1e-5 {
        -96.0
    } else {
        (20.0 * gain.log10()).clamp(-96.0, 12.05)
    }
}

/// Monotonically increasing committed editing revision number.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RevisionNumber(pub u64);

impl RevisionNumber {
    pub const INITIAL: Self = Self(1);

    pub fn next(self) -> Self {
        Self(self.0.checked_add(1).expect("revision number exhausted"))
    }
}

/// SHA-256 digest formatted as `"sha256:<hex>"`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StateDigest(pub String);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub number: RevisionNumber,
    pub state_digest: StateDigest,
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProposalId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AnnotationId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EvidenceId(pub String);

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ExportJobId(pub String);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportApprovalMode {
    #[default]
    ConfirmBeforeExport,
    ExportImmediately,
}

impl ExportApprovalMode {
    pub fn parse(raw: &str) -> Result<Self, String> {
        match raw {
            "confirm_before_export" => Ok(Self::ConfirmBeforeExport),
            "export_immediately" => Ok(Self::ExportImmediately),
            other => Err(format!(
                "不正な approval_mode です: {other} (confirm_before_export / export_immediately)"
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExportJobStatus {
    PendingUserApproval,
    Running,
    Succeeded,
    Failed,
    Rejected,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ResolvedExportSettings {
    pub preset: String,
    pub crf: String,
    pub aspect_ratio: String,
    pub fit_mode: String,
    pub burn_subtitles: bool,
}

impl ResolvedExportSettings {
    pub fn from_export_settings(settings: ExportSettings) -> Self {
        let canvas = settings.canvas_layout();
        Self {
            preset: settings.preset_str().to_owned(),
            crf: settings.crf().to_owned(),
            aspect_ratio: canvas.aspect_ratio.as_str().to_owned(),
            fit_mode: match canvas.fit_mode {
                crate::project::CanvasFitMode::Contain => "contain".to_owned(),
                crate::project::CanvasFitMode::Cover => "cover".to_owned(),
            },
            burn_subtitles: settings.burn_subtitles(),
        }
    }
}

#[derive(Clone)]
pub struct ExportJob {
    pub id: ExportJobId,
    pub locked_revision: RevisionNumber,
    pub locked_state_digest: StateDigest,
    pub output_path: Option<PathBuf>,
    pub final_output_path: Option<PathBuf>,
    pub resolved_settings: ResolvedExportSettings,
    pub approval_mode: ExportApprovalMode,
    pub status: ExportJobStatus,
    pub error: Option<String>,
    pub(crate) snapshot: ExportSnapshot,
}

#[derive(Clone, Debug)]
pub struct RequestExportRequest {
    pub committed_revision: RevisionNumber,
    pub output_path: Option<PathBuf>,
    pub settings: ExportSettings,
    pub approval_mode: ExportApprovalMode,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExpectedDigests {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline: Option<StateDigest>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub subtitles: BTreeMap<String, StateDigest>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub tracks: BTreeMap<String, StateDigest>,
}

impl ExpectedDigests {
    pub fn capture(project: &Project, subtitle_ids: &[&str], track_names: &[&str]) -> Self {
        let mut subtitles = BTreeMap::new();
        if subtitle_ids.len() > 4 {
            let by_id: std::collections::HashMap<&str, &Caption> = project
                .captions
                .iter()
                .map(|caption| (caption.id.as_str(), caption))
                .collect();
            for &id in subtitle_ids {
                if let Some(caption) = by_id.get(id) {
                    subtitles.insert(id.to_owned(), compute_caption_digest(caption));
                }
            }
        } else {
            for &id in subtitle_ids {
                if let Some(caption) = project.captions.iter().find(|caption| caption.id == id) {
                    subtitles.insert(id.to_owned(), compute_caption_digest(caption));
                }
            }
        }
        let mut tracks = BTreeMap::new();
        for &name in track_names {
            if let Some(track) = project.audio.iter().find(|track| track.name == name) {
                tracks.insert(name.to_owned(), compute_track_digest(track));
            }
        }
        Self {
            timeline: Some(compute_state_digest(project)),
            subtitles,
            tracks,
        }
    }

    pub fn mismatched_targets(&self, project: &Project) -> Vec<String> {
        let computed;
        let current_digest = if self.timeline.is_some() {
            computed = compute_state_digest(project);
            Some(&computed)
        } else {
            None
        };
        self.mismatched_targets_with_digest(project, current_digest)
    }

    pub fn mismatched_targets_with_digest(
        &self,
        project: &Project,
        current_state_digest: Option<&StateDigest>,
    ) -> Vec<String> {
        let mut changed = Vec::new();
        if let Some(expected) = &self.timeline {
            let matches = match current_state_digest {
                Some(current) => *expected == *current,
                None => *expected == compute_state_digest(project),
            };
            if !matches {
                changed.push("timeline".to_owned());
            }
        }
        if self.subtitles.len() > 4 {
            let by_id: std::collections::HashMap<&str, &Caption> = project
                .captions
                .iter()
                .map(|caption| (caption.id.as_str(), caption))
                .collect();
            for (id, expected) in &self.subtitles {
                let matches = by_id
                    .get(id.as_str())
                    .is_some_and(|caption| compute_caption_digest(caption) == *expected);
                if !matches {
                    changed.push(format!("subtitle:{id}"));
                }
            }
        } else {
            for (id, expected) in &self.subtitles {
                let matches = project
                    .captions
                    .iter()
                    .find(|caption| caption.id == *id)
                    .is_some_and(|caption| compute_caption_digest(caption) == *expected);
                if !matches {
                    changed.push(format!("subtitle:{id}"));
                }
            }
        }
        for (name, expected) in &self.tracks {
            let matches = project
                .audio
                .iter()
                .find(|track| track.name == *name)
                .is_some_and(|track| compute_track_digest(track) == *expected);
            if !matches {
                changed.push(format!("track:{name}"));
            }
        }
        changed
    }
}

#[derive(Serialize)]
struct CanonicalProjectState<'a> {
    clip: Option<ClipRange>,
    captions_use_source_time: bool,
    subtitle_style: &'a SubtitleStyle,
    captions: &'a [Caption],
    audio: &'a [Track],
    video_tracks: &'a [VideoTrack],
    video_clips: &'a [VideoClip],
    audio_clips: &'a [AudioClip],
    muted_audio_tracks: &'a BTreeSet<String>,
    canvas: &'a VideoCanvas,
    processing_graph: &'a ProcessingGraph,
    project_subtitle_style_patch: &'a SubtitleStylePatch,
    speaker_subtitle_styles: &'a BTreeMap<String, SubtitleStylePatch>,
    subtitle_style_overrides: &'a BTreeMap<String, SubtitleStylePatch>,
}

/// Excludes saved history archive and media paths.
pub fn compute_state_digest(project: &Project) -> StateDigest {
    let view = CanonicalProjectState {
        clip: project.clip,
        captions_use_source_time: project.captions_use_source_time,
        subtitle_style: &project.subtitle_style,
        captions: &project.captions,
        audio: &project.audio,
        video_tracks: &project.video_tracks,
        video_clips: &project.video_clips,
        audio_clips: &project.audio_clips,
        muted_audio_tracks: &project.muted_audio_tracks,
        canvas: &project.canvas,
        processing_graph: &project.processing_graph,
        project_subtitle_style_patch: &project.project_subtitle_style_patch,
        speaker_subtitle_styles: &project.speaker_subtitle_styles,
        subtitle_style_overrides: &project.subtitle_style_overrides,
    };
    let encoded = serde_json::to_vec(&view).expect("canonical project state serializes");
    StateDigest(sha256_prefixed(&encoded))
}

pub fn compute_caption_digest(caption: &Caption) -> StateDigest {
    let encoded = serde_json::to_vec(caption).expect("caption serializes");
    StateDigest(sha256_prefixed(&encoded))
}

pub fn compute_track_digest(track: &Track) -> StateDigest {
    let encoded = serde_json::to_vec(track).expect("track serializes");
    StateDigest(sha256_prefixed(&encoded))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProposalStatus {
    Draft,
    PendingReview,
    Accepted,
    Rejected,
    Superseded,
    Discarded,
}

impl ProposalStatus {
    pub fn is_open(self) -> bool {
        matches!(self, Self::Draft | Self::PendingReview)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    Pass,
    Warn,
    Fail,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VerificationCheckResult {
    pub kind: String,
    pub status: VerificationStatus,
    pub detail: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metrics: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VerificationEvidence {
    pub id: EvidenceId,
    pub proposal_id: ProposalId,
    pub proposal_version: u32,
    pub base_revision: RevisionNumber,
    pub overall_status: VerificationStatus,
    pub results: Vec<VerificationCheckResult>,
    #[serde(default)]
    pub review_hotspots_us: Vec<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AnnotationTarget {
    Subtitle {
        subtitle_id: String,
    },
    WaveformSpan {
        track_id: String,
        start_us: i64,
        end_us: i64,
    },
    Clip {
        clip_id: String,
    },
    CanvasRect {
        x_ppm: u32,
        y_ppm: u32,
        w_ppm: u32,
        h_ppm: u32,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AnnotationStatus {
    Open,
    Resolved,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Annotation {
    pub id: AnnotationId,
    pub base_revision: RevisionNumber,
    pub target: AnnotationTarget,
    pub comment: String,
    pub attached_context: serde_json::Value,
    pub status: AnnotationStatus,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Proposal {
    pub id: ProposalId,
    pub version: u32,
    pub base_revision: RevisionNumber,
    pub expected_digests: ExpectedDigests,
    pub summary: String,
    pub rationale: String,
    pub annotation_ids: Vec<AnnotationId>,
    pub operations: Vec<Edit>,
    pub status: ProposalStatus,
    pub evidence: Option<VerificationEvidence>,
    pub review_note: Option<String>,
    pub focus_timestamps_us: Vec<i64>,
    pub reject_reason: Option<String>,
    pub committed_revision: Option<RevisionNumber>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollback_of: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ProposeRollbackRequest {
    pub base_revision: RevisionNumber,
    pub target_history_entry_id: String,
    pub dependency_policy: RollbackPolicy,
    pub confirm_cascade: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProposeRollbackOutcome {
    pub analysis: RollbackAnalysis,
    pub proposal_id: Option<ProposalId>,
    pub status: &'static str,
}

#[derive(Clone, Debug)]
pub struct ProposeEditsRequest {
    pub base_revision: RevisionNumber,
    pub expected_digests: ExpectedDigests,
    pub summary: String,
    pub rationale: String,
    pub annotation_ids: Vec<AnnotationId>,
    pub operations: Vec<Edit>,
}

#[derive(Clone, Debug)]
pub struct UpdateProposalRequest {
    pub proposal_id: ProposalId,
    pub base_revision: RevisionNumber,
    pub expected_digests: ExpectedDigests,
    pub rationale: String,
    pub operations: Vec<Edit>,
}

/// Domain errors matching DESIGN.md section 2.0 error codes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProposalError {
    StaleReference {
        expected_revision: RevisionNumber,
        current_revision: RevisionNumber,
        changed_targets: Vec<String>,
    },
    ValidationFailed {
        operation_index: usize,
        reason: String,
    },
    InvalidTransition {
        proposal_id: ProposalId,
        from: ProposalStatus,
        action: &'static str,
    },
    VerificationRequired {
        proposal_id: ProposalId,
    },
    ProposalNotFound(ProposalId),
    DependencyConflict {
        target_history_entry_id: String,
        impacted_descendants: Vec<ImpactedDescendant>,
        requires_explicit_confirmation: bool,
    },
    HistoryEntryNotFound(String),
    ExportJobNotFound(ExportJobId),
}

impl ProposalError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::StaleReference { .. } => "STALE_REFERENCE",
            Self::ValidationFailed { .. } => "VALIDATION_FAILED",
            Self::InvalidTransition { .. } => "INVALID_TRANSITION",
            Self::VerificationRequired { .. } => "VERIFICATION_REQUIRED",
            Self::ProposalNotFound(_) => "PROPOSAL_NOT_FOUND",
            Self::DependencyConflict { .. } => "DEPENDENCY_CONFLICT",
            Self::HistoryEntryNotFound(_) => "VALIDATION_FAILED",
            Self::ExportJobNotFound(_) => "VALIDATION_FAILED",
        }
    }
}

impl fmt::Display for ProposalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::StaleReference {
                expected_revision,
                current_revision,
                changed_targets,
            } => write!(
                f,
                "STALE_REFERENCE: expected revision {}, current revision {}, changed targets {:?}",
                expected_revision.0, current_revision.0, changed_targets
            ),
            Self::ValidationFailed {
                operation_index,
                reason,
            } => write!(
                f,
                "VALIDATION_FAILED at operation {operation_index}: {reason}"
            ),
            Self::InvalidTransition {
                proposal_id,
                from,
                action,
            } => write!(
                f,
                "INVALID_TRANSITION: cannot {action} proposal {} from {:?}",
                proposal_id.0, from
            ),
            Self::VerificationRequired { proposal_id } => write!(
                f,
                "VERIFICATION_REQUIRED: proposal {} needs passing verification evidence",
                proposal_id.0
            ),
            Self::ProposalNotFound(id) => write!(f, "PROPOSAL_NOT_FOUND: {}", id.0),
            Self::DependencyConflict {
                target_history_entry_id,
                impacted_descendants,
                ..
            } => write!(
                f,
                "DEPENDENCY_CONFLICT: rollback of {target_history_entry_id} impacts {} descendant change(s)",
                impacted_descendants.len()
            ),
            Self::HistoryEntryNotFound(id) => {
                write!(f, "VALIDATION_FAILED: history entry not found: {id}")
            }
            Self::ExportJobNotFound(id) => {
                write!(f, "VALIDATION_FAILED: export job not found: {}", id.0)
            }
        }
    }
}

impl std::error::Error for ProposalError {}

/// Committed mutations are restricted to [`crate::human_review::HumanReviewController`];
/// staging goes through [`McpProposalService`].
pub struct EditingSession {
    pub(crate) project: Project,
    pub(crate) duration_us: i64,
    pub(crate) history: EditHistory,
    pub(crate) revision: Revision,
    pub(crate) proposals: Vec<Proposal>,
    pub(crate) annotations: Vec<Annotation>,
    pub(crate) local_transcriptions: BTreeMap<String, Vec<Caption>>,
    pub(crate) latest_local_transcription_id: Option<String>,
    pub(crate) export_jobs: Vec<ExportJob>,
    next_proposal_seq: u64,
    next_annotation_seq: u64,
    next_evidence_seq: u64,
    next_job_seq: u64,
    next_export_seq: u64,
}

impl EditingSession {
    pub fn new(project: Project, duration_us: i64) -> Self {
        Self::with_history(project, duration_us, EditHistory::default())
    }

    pub fn with_history(project: Project, duration_us: i64, history: EditHistory) -> Self {
        let digest = compute_state_digest(&project);
        Self {
            project,
            duration_us,
            history,
            revision: Revision {
                number: RevisionNumber::INITIAL,
                state_digest: digest,
            },
            proposals: Vec::new(),
            annotations: Vec::new(),
            local_transcriptions: BTreeMap::new(),
            latest_local_transcription_id: None,
            export_jobs: Vec::new(),
            next_proposal_seq: 0,
            next_annotation_seq: 0,
            next_evidence_seq: 0,
            next_job_seq: 0,
            next_export_seq: 0,
        }
    }

    pub fn project(&self) -> &Project {
        &self.project
    }

    pub fn duration_us(&self) -> i64 {
        self.duration_us
    }

    pub fn history(&self) -> &EditHistory {
        &self.history
    }

    pub fn revision(&self) -> &Revision {
        &self.revision
    }

    pub fn proposals(&self) -> &[Proposal] {
        &self.proposals
    }

    pub fn proposal(&self, id: &ProposalId) -> Option<&Proposal> {
        self.proposals.iter().find(|proposal| proposal.id == *id)
    }

    pub fn annotations(&self) -> &[Annotation] {
        &self.annotations
    }

    pub fn expected_digests_for(
        &self,
        subtitle_ids: &[&str],
        track_names: &[&str],
    ) -> ExpectedDigests {
        ExpectedDigests::capture(&self.project, subtitle_ids, track_names)
    }

    pub(crate) fn allocate_proposal_id(&mut self) -> ProposalId {
        self.next_proposal_seq += 1;
        ProposalId(format!("prop_{:03}", self.next_proposal_seq))
    }

    pub(crate) fn allocate_annotation_id(&mut self) -> AnnotationId {
        self.next_annotation_seq += 1;
        AnnotationId(format!("ann_{:03}", self.next_annotation_seq))
    }

    pub(crate) fn allocate_evidence_id(&mut self) -> EvidenceId {
        self.next_evidence_seq += 1;
        EvidenceId(format!("ev_{:03}", self.next_evidence_seq))
    }

    pub(crate) fn allocate_job_id(&mut self) -> String {
        self.next_job_seq += 1;
        format!("job_{:03}", self.next_job_seq)
    }

    pub(crate) fn allocate_export_job_id(&mut self) -> ExportJobId {
        self.next_export_seq += 1;
        ExportJobId(format!("exp_{:03}", self.next_export_seq))
    }

    pub fn export_jobs(&self) -> &[ExportJob] {
        &self.export_jobs
    }

    pub(crate) fn export_job_mut(
        &mut self,
        id: &ExportJobId,
    ) -> Result<&mut ExportJob, ProposalError> {
        self.export_jobs
            .iter_mut()
            .find(|job| job.id == *id)
            .ok_or_else(|| ProposalError::ExportJobNotFound(id.clone()))
    }

    pub(crate) fn check_freshness(
        &self,
        base_revision: RevisionNumber,
        expected_digests: &ExpectedDigests,
    ) -> Result<(), ProposalError> {
        let mut changed_targets = expected_digests
            .mismatched_targets_with_digest(&self.project, Some(&self.revision.state_digest));
        if base_revision != self.revision.number || !changed_targets.is_empty() {
            if changed_targets.is_empty() {
                changed_targets.push("revision".to_owned());
            }
            return Err(ProposalError::StaleReference {
                expected_revision: base_revision,
                current_revision: self.revision.number,
                changed_targets,
            });
        }
        Ok(())
    }

    pub(crate) fn bump_revision(&mut self) -> Revision {
        self.revision = Revision {
            number: self.revision.number.next(),
            state_digest: compute_state_digest(&self.project),
        };
        self.revision.clone()
    }

    pub(crate) fn proposal_mut(&mut self, id: &ProposalId) -> Result<&mut Proposal, ProposalError> {
        self.proposals
            .iter_mut()
            .find(|proposal| proposal.id == *id)
            .ok_or_else(|| ProposalError::ProposalNotFound(id.clone()))
    }
}

pub(crate) fn validate_operations_atomically(
    project: &Project,
    duration_us: i64,
    operations: &[Edit],
) -> Result<Project, ProposalError> {
    if operations.is_empty() {
        return Err(ProposalError::ValidationFailed {
            operation_index: 0,
            reason: "編集提案には1件以上の編集操作が必要です".to_owned(),
        });
    }
    let mut staged = project.clone();
    for (operation_index, edit) in operations.iter().enumerate() {
        let mut candidate = edit.clone();
        candidate
            .exchange(&mut staged, duration_us)
            .map_err(|error| ProposalError::ValidationFailed {
                operation_index,
                reason: error.to_string(),
            })?;
    }
    Ok(staged)
}

pub(crate) fn apply_edits_via_history(
    project: &mut Project,
    duration_us: i64,
    history: &mut EditHistory,
    operations: &[Edit],
) -> Result<(Vec<EditTarget>, Vec<Edit>), ProposalError> {
    validate_operations_atomically(project, duration_us, operations)?;
    let mut targets = Vec::with_capacity(operations.len());
    let mut inverse_edits = Vec::with_capacity(operations.len());
    for (operation_index, edit) in operations.iter().enumerate() {
        let applied = history
            .apply_with_inverse(project, duration_us, edit.clone())
            .map_err(|error| ProposalError::ValidationFailed {
                operation_index,
                reason: error.to_string(),
            })?;
        if let Some((target, inverse)) = applied {
            targets.push(target);
            inverse_edits.push(inverse);
        }
    }
    inverse_edits.reverse();
    Ok((targets, inverse_edits))
}

/// Omits accept/reject methods and `&mut EditingSession` access so `meditor-mcp`
/// cannot commit proposals at compile time.
pub struct McpProposalService<'a> {
    session: &'a mut EditingSession,
}

impl<'a> McpProposalService<'a> {
    /// MCP tools exposed to external agents; `accept_proposal` is omitted by design.
    pub const EXPOSED_TOOLS: &'static [&'static str] = &[
        "inspect_project_state",
        "read_timeline_window",
        "read_transcription",
        "inspect_video_frame",
        "measure_audio_loudness",
        "analyze_waveform_and_speech",
        "read_annotations",
        "propose_edits",
        "update_proposal",
        "discard_proposal",
        "propose_rollback",
        "run_local_media_job",
        "request_export",
        "verify_proposal",
        "compare_proposal_frames",
        "submit_proposal_for_review",
        "get_review_status",
    ];

    pub fn new(session: &'a mut EditingSession) -> Self {
        Self { session }
    }

    pub fn exposed_tools() -> &'static [&'static str] {
        Self::EXPOSED_TOOLS
    }

    pub fn current_revision(&self) -> &Revision {
        self.session.revision()
    }

    pub fn project(&self) -> &Project {
        self.session.project()
    }

    pub fn duration_us(&self) -> i64 {
        self.session.duration_us()
    }

    pub fn proposals(&self) -> &[Proposal] {
        self.session.proposals()
    }

    pub fn proposal(&self, id: &ProposalId) -> Option<&Proposal> {
        self.session.proposal(id)
    }

    pub fn history_entries(&self) -> &[HistoryEntry] {
        self.session.history().entries()
    }

    pub fn allocate_job_id(&mut self) -> String {
        self.session.allocate_job_id()
    }

    pub fn record_proxy(&mut self, proxy_path: PathBuf, metadata: ProxyMetadata) {
        self.session.project.proxy = proxy_path;
        self.session.project.proxy_metadata = Some(metadata);
    }

    pub fn record_separated_tracks(&mut self, tracks: Vec<Track>) {
        for track in tracks {
            if let Some(existing) = self
                .session
                .project
                .audio
                .iter_mut()
                .find(|existing| existing.name == track.name)
            {
                *existing = track;
            } else {
                self.session.project.audio.push(track);
            }
        }
        self.session.revision.state_digest = compute_state_digest(&self.session.project);
    }

    pub fn record_local_transcription(&mut self, result_id: String, utterances: Vec<Caption>) {
        self.session.latest_local_transcription_id = Some(result_id.clone());
        self.session
            .local_transcriptions
            .insert(result_id, utterances);
    }

    pub fn latest_local_transcription(&self) -> Option<&[Caption]> {
        self.session
            .latest_local_transcription_id
            .as_deref()
            .and_then(|id| self.session.local_transcriptions.get(id))
            .map(Vec::as_slice)
    }

    pub fn export_jobs(&self) -> &[ExportJob] {
        self.session.export_jobs()
    }

    pub fn request_export(
        &mut self,
        request: RequestExportRequest,
    ) -> Result<&ExportJob, ProposalError> {
        let current_rev = self.session.revision.number;
        if request.committed_revision != current_rev {
            return Err(ProposalError::StaleReference {
                expected_revision: request.committed_revision,
                current_revision: current_rev,
                changed_targets: vec!["revision".to_owned()],
            });
        }
        if request.approval_mode == ExportApprovalMode::ExportImmediately
            && request.output_path.is_none()
        {
            return Err(ProposalError::ValidationFailed {
                operation_index: 0,
                reason: "approval_mode=\"export_immediately\" では output_path が必須です"
                    .to_owned(),
            });
        }

        let snapshot = ExportSnapshot::capture(
            &self.session.project,
            self.session.duration_us,
            0,
            0,
            request.settings,
        );
        let id = self.session.allocate_export_job_id();
        let resolved_settings = ResolvedExportSettings::from_export_settings(request.settings);
        let locked_state_digest = self.session.revision.state_digest.clone();

        let (status, final_output_path, error) = match request.approval_mode {
            ExportApprovalMode::ConfirmBeforeExport => {
                (ExportJobStatus::PendingUserApproval, None, None)
            }
            ExportApprovalMode::ExportImmediately => {
                let dest = request.output_path.clone().expect("checked above");
                match snapshot.clone().write(dest) {
                    Ok(written) => (ExportJobStatus::Succeeded, Some(written), None),
                    Err(err) => (ExportJobStatus::Failed, None, Some(err.to_string())),
                }
            }
        };

        self.session.export_jobs.push(ExportJob {
            id,
            locked_revision: current_rev,
            locked_state_digest,
            output_path: request.output_path,
            final_output_path,
            resolved_settings,
            approval_mode: request.approval_mode,
            status,
            error,
            snapshot,
        });
        Ok(self
            .session
            .export_jobs
            .last()
            .expect("just pushed export job"))
    }

    pub fn resolve_project(
        &self,
        proposal_id: Option<&ProposalId>,
    ) -> Result<Project, ProposalError> {
        match proposal_id {
            None => Ok(self.session.project().clone()),
            Some(id) => self.preview_proposal(id),
        }
    }

    pub fn expected_digests_for(
        &self,
        subtitle_ids: &[&str],
        track_names: &[&str],
    ) -> ExpectedDigests {
        self.session.expected_digests_for(subtitle_ids, track_names)
    }

    pub fn read_annotations(&self, only_open: bool) -> Vec<&Annotation> {
        self.session
            .annotations
            .iter()
            .filter(|annotation| !only_open || annotation.status == AnnotationStatus::Open)
            .collect()
    }

    pub fn propose_edits(
        &mut self,
        request: ProposeEditsRequest,
    ) -> Result<&Proposal, ProposalError> {
        self.session
            .check_freshness(request.base_revision, &request.expected_digests)?;
        validate_operations_atomically(
            &self.session.project,
            self.session.duration_us,
            &request.operations,
        )?;
        let id = self.session.allocate_proposal_id();
        self.session.proposals.push(Proposal {
            id,
            version: 1,
            base_revision: request.base_revision,
            expected_digests: request.expected_digests,
            summary: request.summary,
            rationale: request.rationale,
            annotation_ids: request.annotation_ids,
            operations: request.operations,
            status: ProposalStatus::Draft,
            evidence: None,
            review_note: None,
            focus_timestamps_us: Vec::new(),
            reject_reason: None,
            committed_revision: None,
            rollback_of: None,
        });
        Ok(self.session.proposals.last().expect("just pushed proposal"))
    }

    pub fn propose_rollback(
        &mut self,
        request: ProposeRollbackRequest,
    ) -> Result<ProposeRollbackOutcome, ProposalError> {
        let current_digest = self.session.revision.state_digest.clone();
        self.session.check_freshness(
            request.base_revision,
            &ExpectedDigests {
                timeline: Some(current_digest),
                ..Default::default()
            },
        )?;
        let analysis = self
            .session
            .history
            .analyze_rollback(&request.target_history_entry_id)
            .map_err(|_| {
                ProposalError::HistoryEntryNotFound(request.target_history_entry_id.clone())
            })?;

        match request.dependency_policy {
            RollbackPolicy::InspectOnly => Ok(ProposeRollbackOutcome {
                analysis,
                proposal_id: None,
                status: "inspected",
            }),
            RollbackPolicy::PreserveIndependent => {
                if !analysis.impacted_descendants.is_empty() {
                    return Err(ProposalError::DependencyConflict {
                        target_history_entry_id: analysis.target_history_entry_id,
                        impacted_descendants: analysis.impacted_descendants,
                        requires_explicit_confirmation: true,
                    });
                }
                let ops = self
                    .session
                    .history
                    .build_rollback_edits(&request.target_history_entry_id, false)
                    .map_err(|err| ProposalError::ValidationFailed {
                        operation_index: 0,
                        reason: err.to_string(),
                    })?;
                validate_operations_atomically(
                    &self.session.project,
                    self.session.duration_us,
                    &ops,
                )?;
                let id = self.session.allocate_proposal_id();
                let expected_digests = ExpectedDigests {
                    timeline: Some(self.session.revision.state_digest.clone()),
                    ..Default::default()
                };
                self.session.proposals.push(Proposal {
                    id: id.clone(),
                    version: 1,
                    base_revision: request.base_revision,
                    expected_digests,
                    summary: format!("差し戻し: {}", analysis.target_summary),
                    rationale: format!(
                        "履歴 {} ({}) の差し戻し（独立した後続変更は保持）",
                        analysis.target_history_entry_id, analysis.target_summary
                    ),
                    annotation_ids: Vec::new(),
                    operations: ops,
                    status: ProposalStatus::Draft,
                    evidence: None,
                    review_note: None,
                    focus_timestamps_us: Vec::new(),
                    reject_reason: None,
                    committed_revision: None,
                    rollback_of: Some(request.target_history_entry_id),
                });
                Ok(ProposeRollbackOutcome {
                    analysis,
                    proposal_id: Some(id),
                    status: "draft",
                })
            }
            RollbackPolicy::CascadeWithConfirmation => {
                if !analysis.impacted_descendants.is_empty() && !request.confirm_cascade {
                    return Ok(ProposeRollbackOutcome {
                        analysis,
                        proposal_id: None,
                        status: "confirmation_required",
                    });
                }
                let ops = self
                    .session
                    .history
                    .build_rollback_edits(&request.target_history_entry_id, true)
                    .map_err(|err| ProposalError::ValidationFailed {
                        operation_index: 0,
                        reason: err.to_string(),
                    })?;
                validate_operations_atomically(
                    &self.session.project,
                    self.session.duration_us,
                    &ops,
                )?;
                let id = self.session.allocate_proposal_id();
                let expected_digests = ExpectedDigests {
                    timeline: Some(self.session.revision.state_digest.clone()),
                    ..Default::default()
                };
                self.session.proposals.push(Proposal {
                    id: id.clone(),
                    version: 1,
                    base_revision: request.base_revision,
                    expected_digests,
                    summary: format!("依存込み差し戻し: {}", analysis.target_summary),
                    rationale: format!(
                        "履歴 {} ({}) および依存する後続変更 {} 件の差し戻し",
                        analysis.target_history_entry_id,
                        analysis.target_summary,
                        analysis.impacted_descendants.len()
                    ),
                    annotation_ids: Vec::new(),
                    operations: ops,
                    status: ProposalStatus::Draft,
                    evidence: None,
                    review_note: None,
                    focus_timestamps_us: Vec::new(),
                    reject_reason: None,
                    committed_revision: None,
                    rollback_of: Some(request.target_history_entry_id),
                });
                Ok(ProposeRollbackOutcome {
                    analysis,
                    proposal_id: Some(id),
                    status: "draft",
                })
            }
        }
    }

    pub fn update_proposal(
        &mut self,
        request: UpdateProposalRequest,
    ) -> Result<&Proposal, ProposalError> {
        self.session
            .check_freshness(request.base_revision, &request.expected_digests)?;
        validate_operations_atomically(
            &self.session.project,
            self.session.duration_us,
            &request.operations,
        )?;
        let proposal = self.session.proposal_mut(&request.proposal_id)?;
        if proposal.status != ProposalStatus::Draft {
            return Err(ProposalError::InvalidTransition {
                proposal_id: request.proposal_id,
                from: proposal.status,
                action: "update_proposal",
            });
        }
        proposal.version += 1;
        proposal.base_revision = request.base_revision;
        proposal.expected_digests = request.expected_digests;
        proposal.rationale = request.rationale;
        proposal.operations = request.operations;
        proposal.evidence = None;
        Ok(proposal)
    }

    pub fn discard_proposal(&mut self, id: &ProposalId) -> Result<&Proposal, ProposalError> {
        let proposal = self.session.proposal_mut(id)?;
        if !proposal.status.is_open() {
            return Err(ProposalError::InvalidTransition {
                proposal_id: id.clone(),
                from: proposal.status,
                action: "discard_proposal",
            });
        }
        proposal.status = ProposalStatus::Discarded;
        Ok(proposal)
    }

    pub fn preview_proposal(&self, id: &ProposalId) -> Result<Project, ProposalError> {
        let proposal = self
            .session
            .proposal(id)
            .ok_or_else(|| ProposalError::ProposalNotFound(id.clone()))?;
        self.session
            .check_freshness(proposal.base_revision, &proposal.expected_digests)?;
        validate_operations_atomically(
            &self.session.project,
            self.session.duration_us,
            &proposal.operations,
        )
    }

    pub fn record_verification(
        &mut self,
        proposal_id: &ProposalId,
        overall_status: VerificationStatus,
        results: Vec<VerificationCheckResult>,
        review_hotspots_us: Vec<i64>,
    ) -> Result<&VerificationEvidence, ProposalError> {
        let (version, base_revision, status) = {
            let proposal = self
                .session
                .proposal(proposal_id)
                .ok_or_else(|| ProposalError::ProposalNotFound(proposal_id.clone()))?;
            (proposal.version, proposal.base_revision, proposal.status)
        };
        if status != ProposalStatus::Draft {
            return Err(ProposalError::InvalidTransition {
                proposal_id: proposal_id.clone(),
                from: status,
                action: "record_verification",
            });
        }
        let evidence_id = self.session.allocate_evidence_id();
        let evidence = VerificationEvidence {
            id: evidence_id,
            proposal_id: proposal_id.clone(),
            proposal_version: version,
            base_revision,
            overall_status,
            results,
            review_hotspots_us,
        };
        let proposal = self.session.proposal_mut(proposal_id)?;
        proposal.evidence = Some(evidence);
        Ok(proposal.evidence.as_ref().expect("evidence just attached"))
    }

    pub fn submit_proposal_for_review(
        &mut self,
        proposal_id: &ProposalId,
        evidence_id: &EvidenceId,
        review_note: impl Into<String>,
        focus_timestamps_us: Vec<i64>,
    ) -> Result<&Proposal, ProposalError> {
        let proposal = self.session.proposal_mut(proposal_id)?;
        if proposal.status != ProposalStatus::Draft {
            return Err(ProposalError::InvalidTransition {
                proposal_id: proposal_id.clone(),
                from: proposal.status,
                action: "submit_proposal_for_review",
            });
        }
        let has_passing_evidence = proposal.evidence.as_ref().is_some_and(|evidence| {
            evidence.id == *evidence_id
                && evidence.proposal_version == proposal.version
                && evidence.overall_status != VerificationStatus::Fail
        });
        if !has_passing_evidence {
            return Err(ProposalError::VerificationRequired {
                proposal_id: proposal_id.clone(),
            });
        }
        proposal.status = ProposalStatus::PendingReview;
        proposal.review_note = Some(review_note.into());
        proposal.focus_timestamps_us = focus_timestamps_us;
        Ok(proposal)
    }

    pub fn get_review_status(&self, id: &ProposalId) -> Result<&Proposal, ProposalError> {
        self.session
            .proposal(id)
            .ok_or_else(|| ProposalError::ProposalNotFound(id.clone()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::SECOND;

    #[test]
    fn record_separated_tracks_inserts_replaces_idempotently_and_syncs_digest() {
        let project = Project::new(
            "recording.mp4".into(),
            vec![Track {
                path: "voice.wav".into(),
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )
        .unwrap();
        let mut session = EditingSession::new(project, 10 * SECOND);
        let initial_rev = session.revision().number;
        let initial_digest = session.revision().state_digest.clone();

        let mut mcp = McpProposalService::new(&mut session);
        mcp.record_separated_tracks(vec![
            Track {
                path: "voice.vocals.wav".into(),
                name: "voice_vocals".into(),
                offset_us: 500_000,
                gain: 1.0,
            },
            Track {
                path: "voice.accompaniment.wav".into(),
                name: "voice_accompaniment".into(),
                offset_us: 500_000,
                gain: 1.0,
            },
        ]);

        assert_eq!(mcp.current_revision().number, initial_rev);
        assert_ne!(mcp.current_revision().state_digest, initial_digest);
        assert_eq!(
            mcp.current_revision().state_digest,
            compute_state_digest(mcp.project())
        );
        assert_eq!(mcp.project().audio.len(), 3);

        mcp.record_separated_tracks(vec![
            Track {
                path: "out/voice.vocals.wav".into(),
                name: "voice_vocals".into(),
                offset_us: 1_000_000,
                gain: 1.0,
            },
            Track {
                path: "out/voice.accompaniment.wav".into(),
                name: "voice_accompaniment".into(),
                offset_us: 1_000_000,
                gain: 1.0,
            },
        ]);

        assert_eq!(mcp.project().audio.len(), 3);
        assert_eq!(
            mcp.project().audio[1].path,
            PathBuf::from("out/voice.vocals.wav")
        );
        assert_eq!(mcp.project().audio[1].offset_us, 1_000_000);
        assert_eq!(
            mcp.project().audio[2].path,
            PathBuf::from("out/voice.accompaniment.wav")
        );
        assert_eq!(mcp.project().audio[2].offset_us, 1_000_000);
        assert_eq!(
            mcp.current_revision().state_digest,
            compute_state_digest(mcp.project())
        );
    }
}
