//! Proposal staging domain types and the MCP-facing proposal service boundary.
//!
//! # Authority boundary
//!
//! [`McpProposalService`] is the sole proposal interface intended for a future
//! `meditor-mcp` layer. By construction, it exposes perception, staging
//! (`propose_edits`, `update_proposal`, `discard_proposal`), verification
//! (`record_verification`, `submit_proposal_for_review`), and status queries
//! (`get_review_status`, `read_annotations`), and intentionally omits any
//! `accept` or `reject` operation.
//!
//! Promoting a proposal into a committed [`Revision`] and [`EditHistory`] entry
//! exists exclusively in [`crate::human_review::HumanReviewController`], which
//! only the human check UI may bind to.

use crate::{
    history::{Edit, EditHistory, EditTarget},
    project::{Caption, ClipRange, Project, Track},
    sha256::sha256_prefixed,
    subtitle_style::SubtitleStyle,
};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, fmt};

/// Monotonically increasing committed editing revision number (starts at 1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RevisionNumber(pub u64);

impl RevisionNumber {
    pub const INITIAL: Self = Self(1);

    pub fn next(self) -> Self {
        Self(self.0.checked_add(1).expect("revision number exhausted"))
    }
}

/// Deterministic SHA-256 digest (`"sha256:<hex>"`) of a committed state or element.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StateDigest(pub String);

/// Committed editing revision pairing a monotonic number with its full state digest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub number: RevisionNumber,
    pub state_digest: StateDigest,
}

/// Branded identifier for a staged edit proposal.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ProposalId(pub String);

/// Branded identifier for a human review annotation.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct AnnotationId(pub String);

/// Branded identifier for a verification evidence bundle.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EvidenceId(pub String);

/// Reference freshness expectations checked at proposal creation, update, and accept time.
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
    /// Captures digests for the current timeline and the named subtitles/tracks.
    pub fn capture(project: &Project, subtitle_ids: &[&str], track_names: &[&str]) -> Self {
        let mut subtitles = BTreeMap::new();
        for &id in subtitle_ids {
            if let Some(caption) = project.captions.iter().find(|caption| caption.id == id) {
                subtitles.insert(id.to_owned(), compute_caption_digest(caption));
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

    /// Returns identifiers of every referenced target whose digest no longer matches `project`.
    pub fn mismatched_targets(&self, project: &Project) -> Vec<String> {
        let mut changed = Vec::new();
        if let Some(expected) = &self.timeline
            && *expected != compute_state_digest(project)
        {
            changed.push("timeline".to_owned());
        }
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
}

/// Computes a deterministic digest of the editable project state (excluding saved history archive).
pub fn compute_state_digest(project: &Project) -> StateDigest {
    let view = CanonicalProjectState {
        clip: project.clip,
        captions_use_source_time: project.captions_use_source_time,
        subtitle_style: &project.subtitle_style,
        captions: &project.captions,
        audio: &project.audio,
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

/// Lifecycle state of a staged [`Proposal`].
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

/// Verification measurements and pass/warn/fail verdict attached to a proposal.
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

/// Target object selected by the human in the check UI when authoring an [`Annotation`].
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

/// Human review note with auto-attached settings and observation context.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Annotation {
    pub id: AnnotationId,
    pub base_revision: RevisionNumber,
    pub target: AnnotationTarget,
    pub comment: String,
    pub attached_context: serde_json::Value,
    pub status: AnnotationStatus,
}

/// A staged bundle of [`Edit`] operations waiting for verification and human review.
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
}

/// Input payload for creating a new staged proposal via [`McpProposalService::propose_edits`].
#[derive(Clone, Debug)]
pub struct ProposeEditsRequest {
    pub base_revision: RevisionNumber,
    pub expected_digests: ExpectedDigests,
    pub summary: String,
    pub rationale: String,
    pub annotation_ids: Vec<AnnotationId>,
    pub operations: Vec<Edit>,
}

/// Input payload for revising an existing draft proposal via [`McpProposalService::update_proposal`].
#[derive(Clone, Debug)]
pub struct UpdateProposalRequest {
    pub proposal_id: ProposalId,
    pub base_revision: RevisionNumber,
    pub expected_digests: ExpectedDigests,
    pub rationale: String,
    pub operations: Vec<Edit>,
}

/// Structured domain errors matching DESIGN.md section 2.0 error codes.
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
}

impl ProposalError {
    pub fn code(&self) -> &'static str {
        match self {
            Self::StaleReference { .. } => "STALE_REFERENCE",
            Self::ValidationFailed { .. } => "VALIDATION_FAILED",
            Self::InvalidTransition { .. } => "INVALID_TRANSITION",
            Self::VerificationRequired { .. } => "VERIFICATION_REQUIRED",
            Self::ProposalNotFound(_) => "PROPOSAL_NOT_FOUND",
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
        }
    }
}

impl std::error::Error for ProposalError {}

/// Single source of truth for an open editing session.
///
/// Mutating committed state through proposal acceptance is intentionally not
/// exposed directly on [`EditingSession`]; callers must go through
/// [`crate::human_review::HumanReviewController`] for human UI actions or
/// [`McpProposalService`] for MCP-exposed operations.
pub struct EditingSession {
    pub(crate) project: Project,
    pub(crate) duration_us: i64,
    pub(crate) history: EditHistory,
    pub(crate) revision: Revision,
    pub(crate) proposals: Vec<Proposal>,
    pub(crate) annotations: Vec<Annotation>,
    next_proposal_seq: u64,
    next_annotation_seq: u64,
    next_evidence_seq: u64,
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
            next_proposal_seq: 0,
            next_annotation_seq: 0,
            next_evidence_seq: 0,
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

    pub(crate) fn check_freshness(
        &self,
        base_revision: RevisionNumber,
        expected_digests: &ExpectedDigests,
    ) -> Result<(), ProposalError> {
        let mut changed_targets = expected_digests.mismatched_targets(&self.project);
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

    pub(crate) fn proposal_mut(
        &mut self,
        id: &ProposalId,
    ) -> Result<&mut Proposal, ProposalError> {
        self.proposals
            .iter_mut()
            .find(|proposal| proposal.id == *id)
            .ok_or_else(|| ProposalError::ProposalNotFound(id.clone()))
    }
}

/// Validates every [`Edit`] in `operations` against a scratch clone of `project`.
/// Never mutates the live project when any operation fails.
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

/// Applies a pre-validated edit bundle through the shared [`EditHistory`] pipeline.
pub(crate) fn apply_edits_via_history(
    project: &mut Project,
    duration_us: i64,
    history: &mut EditHistory,
    operations: &[Edit],
) -> Result<Vec<EditTarget>, ProposalError> {
    validate_operations_atomically(project, duration_us, operations)?;
    let mut targets = Vec::with_capacity(operations.len());
    for (operation_index, edit) in operations.iter().enumerate() {
        let applied = history
            .apply(project, duration_us, edit.clone())
            .map_err(|error| ProposalError::ValidationFailed {
                operation_index,
                reason: error.to_string(),
            })?;
        if let Some(target) = applied {
            targets.push(target);
        }
    }
    Ok(targets)
}

/// MCP-facing proposal service bound by `meditor-mcp`.
///
/// This type intentionally has NO `accept_proposal`, NO `reject_proposal`, and
/// NO escape hatch to `&mut EditingSession`, enforcing at compile time that the
/// MCP layer cannot accept proposals on behalf of a human.
pub struct McpProposalService<'a> {
    session: &'a mut EditingSession,
}

impl<'a> McpProposalService<'a> {
    /// Authoritative list of MCP tools exposed to external AI agents.
    /// Notice that `accept_proposal` is absent by design.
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

    /// Validates reference freshness and all operations atomically, then stages a `Draft` proposal.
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
        });
        Ok(self.session.proposals.last().expect("just pushed proposal"))
    }

    /// Replaces operations of an existing `Draft` proposal after re-checking freshness and validity.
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

    /// Discards an open (`Draft` or `PendingReview`) proposal without changing committed state.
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

    /// Builds a virtual staged [`Project`] snapshot by applying the proposal on a clone.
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

    /// Attaches verification measurements (`VerificationEvidence`) to a `Draft` proposal.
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

    /// Submits a verified `Draft` proposal to the check UI's review queue (`PendingReview`).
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
