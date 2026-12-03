//! Human-only review and direct-edit API for the check UI.
//!
//! Kept separate from [`crate::proposal`] so an MCP server importing only
//! [`crate::proposal::McpProposalService`] cannot expose proposal acceptance.

use crate::{
    history::{ChangeActor, Edit, EditTarget, summarize_edit_batch},
    proposal::{
        Annotation, AnnotationId, AnnotationStatus, AnnotationTarget, EditingSession, ExportJob,
        ExportJobId, ExportJobStatus, Proposal, ProposalError, ProposalId, ProposalStatus,
        Revision, VerificationStatus, apply_edits_via_history,
    },
};
use anyhow::Result;
use std::path::PathBuf;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AcceptOutcome {
    pub proposal_id: ProposalId,
    pub committed_revision: Revision,
    pub applied_targets: Vec<EditTarget>,
    pub resolved_annotations: Vec<AnnotationId>,
    pub history_entry_id: Option<String>,
}

pub struct HumanReviewController<'a> {
    session: &'a mut EditingSession,
}

impl<'a> HumanReviewController<'a> {
    pub fn new(session: &'a mut EditingSession) -> Self {
        Self { session }
    }

    /// Marks the proposal [`ProposalStatus::Superseded`] if freshness check fails.
    pub fn accept_proposal(&mut self, id: &ProposalId) -> Result<AcceptOutcome, ProposalError> {
        let (
            status,
            base_revision,
            expected_digests,
            operations,
            annotation_ids,
            summary,
            rollback_of,
            verified,
        ) = {
            let proposal = self
                .session
                .proposal(id)
                .ok_or_else(|| ProposalError::ProposalNotFound(id.clone()))?;
            let verified = proposal.evidence.as_ref().is_some_and(|evidence| {
                evidence.proposal_version == proposal.version
                    && evidence.overall_status != VerificationStatus::Fail
            });
            (
                proposal.status,
                proposal.base_revision,
                proposal.expected_digests.clone(),
                proposal.operations.clone(),
                proposal.annotation_ids.clone(),
                proposal.summary.clone(),
                proposal.rollback_of.clone(),
                verified,
            )
        };

        if status != ProposalStatus::PendingReview {
            return Err(ProposalError::InvalidTransition {
                proposal_id: id.clone(),
                from: status,
                action: "accept_proposal",
            });
        }
        if !verified {
            return Err(ProposalError::VerificationRequired {
                proposal_id: id.clone(),
            });
        }

        if let Err(stale) = self
            .session
            .check_freshness(base_revision, &expected_digests)
        {
            if let Ok(proposal) = self.session.proposal_mut(id) {
                proposal.status = ProposalStatus::Superseded;
            }
            return Err(stale);
        }

        let (touched_targets, affected_range, structural) =
            summarize_edit_batch(&self.session.project, &operations);
        let (applied_targets, inverse_edits) = apply_edits_via_history(
            &mut self.session.project,
            self.session.duration_us,
            &mut self.session.history,
            &operations,
        )?;
        let committed_revision = self.session.bump_revision();
        let history_entry_id = if !inverse_edits.is_empty() {
            Some(
                self.session
                    .history
                    .record_entry(
                        committed_revision.number.0,
                        ChangeActor::Ai,
                        summary,
                        rollback_of,
                        inverse_edits,
                        touched_targets,
                        affected_range,
                        structural,
                    )
                    .id
                    .clone(),
            )
        } else {
            None
        };

        for proposal in &mut self.session.proposals {
            if proposal.id == *id {
                proposal.status = ProposalStatus::Accepted;
                proposal.committed_revision = Some(committed_revision.number);
            } else if proposal.status.is_open() {
                proposal.status = ProposalStatus::Superseded;
            }
        }

        let mut resolved_annotations = Vec::new();
        for annotation in &mut self.session.annotations {
            if annotation_ids.contains(&annotation.id)
                && annotation.status == AnnotationStatus::Open
            {
                annotation.status = AnnotationStatus::Resolved;
                resolved_annotations.push(annotation.id.clone());
            }
        }

        Ok(AcceptOutcome {
            proposal_id: id.clone(),
            committed_revision,
            applied_targets,
            resolved_annotations,
            history_entry_id,
        })
    }

    pub fn reject_proposal(
        &mut self,
        id: &ProposalId,
        reason: impl Into<String>,
    ) -> Result<&Proposal, ProposalError> {
        let proposal = self.session.proposal_mut(id)?;
        if proposal.status != ProposalStatus::PendingReview {
            return Err(ProposalError::InvalidTransition {
                proposal_id: id.clone(),
                from: proposal.status,
                action: "reject_proposal",
            });
        }
        proposal.status = ProposalStatus::Rejected;
        proposal.reject_reason = Some(reason.into());
        Ok(proposal)
    }

    pub fn add_annotation(
        &mut self,
        target: AnnotationTarget,
        comment: impl Into<String>,
        attached_context: serde_json::Value,
    ) -> &Annotation {
        let id = self.session.allocate_annotation_id();
        let base_revision = self.session.revision.number;
        self.session.annotations.push(Annotation {
            id,
            base_revision,
            target,
            comment: comment.into(),
            attached_context,
            status: AnnotationStatus::Open,
        });
        self.session
            .annotations
            .last()
            .expect("just pushed annotation")
    }

    pub fn apply_direct_edit(
        &mut self,
        edit: Edit,
    ) -> Result<Option<(Revision, EditTarget)>, ProposalError> {
        let (touched_targets, affected_range, structural) =
            summarize_edit_batch(&self.session.project, std::slice::from_ref(&edit));
        let applied = self
            .session
            .history
            .apply_with_inverse(&mut self.session.project, self.session.duration_us, edit)
            .map_err(|error| ProposalError::ValidationFailed {
                operation_index: 0,
                reason: error.to_string(),
            })?;
        Ok(applied.map(|(target, inverse)| {
            let rev = self.session.bump_revision();
            self.session.history.record_entry(
                rev.number.0,
                ChangeActor::Human,
                format!("人手微調整 ({:?})", target),
                None,
                vec![inverse],
                touched_targets,
                affected_range,
                structural,
            );
            (rev, target)
        }))
    }

    pub fn undo(&mut self) -> Result<Option<(Revision, EditTarget)>> {
        let target = self
            .session
            .history
            .undo(&mut self.session.project, self.session.duration_us)?;
        Ok(target.map(|target| (self.session.bump_revision(), target)))
    }

    pub fn redo(&mut self) -> Result<Option<(Revision, EditTarget)>> {
        let target = self
            .session
            .history
            .redo(&mut self.session.project, self.session.duration_us)?;
        Ok(target.map(|target| (self.session.bump_revision(), target)))
    }

    pub fn list_export_jobs(&self) -> &[ExportJob] {
        self.session.export_jobs()
    }

    /// Human-only export approval: executes the snapshot locked at `request_export` time.
    pub fn approve_export_job(
        &mut self,
        id: &ExportJobId,
        output_path_override: Option<PathBuf>,
    ) -> Result<&ExportJob, ProposalError> {
        let job = self.session.export_job_mut(id)?;
        if job.status != ExportJobStatus::PendingUserApproval {
            return Err(ProposalError::ValidationFailed {
                operation_index: 0,
                reason: format!(
                    "書き出しジョブ {} は状態 {:?} のため承認開始できません",
                    id.0, job.status
                ),
            });
        }
        let destination = output_path_override
            .or_else(|| job.output_path.clone())
            .ok_or_else(|| ProposalError::ValidationFailed {
                operation_index: 0,
                reason: "書き出し先パス (output_path) を指定してください".to_owned(),
            })?;
        job.status = ExportJobStatus::Running;
        match job.snapshot.clone().write(destination) {
            Ok(written) => {
                job.status = ExportJobStatus::Succeeded;
                job.final_output_path = Some(written);
                job.error = None;
            }
            Err(err) => {
                job.status = ExportJobStatus::Failed;
                job.error = Some(err.to_string());
            }
        }
        Ok(job)
    }

    pub fn reject_export_job(
        &mut self,
        id: &ExportJobId,
        reason: impl Into<String>,
    ) -> Result<&ExportJob, ProposalError> {
        let job = self.session.export_job_mut(id)?;
        if job.status != ExportJobStatus::PendingUserApproval {
            return Err(ProposalError::ValidationFailed {
                operation_index: 0,
                reason: format!(
                    "書き出しジョブ {} は状態 {:?} のため却下できません",
                    id.0, job.status
                ),
            });
        }
        job.status = ExportJobStatus::Rejected;
        job.error = Some(reason.into());
        Ok(job)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        project::{Caption, ClipRange, Project, SECOND},
        proposal::{
            McpProposalService, ProposeEditsRequest, RevisionNumber, VerificationCheckResult,
        },
    };
    use serde_json::json;
    use std::collections::BTreeMap;

    const DURATION: i64 = 60 * SECOND;

    fn sample_session() -> EditingSession {
        let mut project = Project::new("recording.mp4".into(), Vec::new()).unwrap();
        project.captions.push(Caption {
            id: "sub_104".into(),
            start_us: 12_220_000,
            end_us: 13_980_000,
            speaker: "話者A".into(),
            text: "ボス戦".into(),
        });
        EditingSession::new(project, DURATION)
    }

    #[test]
    fn proposal_lifecycle_applies_via_edit_history_and_resolves_annotations() {
        let mut session = sample_session();
        let annotation_id = {
            let mut ui = HumanReviewController::new(&mut session);
            ui.add_annotation(
                AnnotationTarget::Subtitle {
                    subtitle_id: "sub_104".into(),
                },
                "文言を整えて",
                json!({ "text": "ボス戦" }),
            )
            .id
            .clone()
        };

        let proposal_id = {
            let mut mcp = McpProposalService::new(&mut session);
            let rev = mcp.current_revision().number;
            let digests = mcp.expected_digests_for(&["sub_104"], &[]);
            let proposal = mcp
                .propose_edits(ProposeEditsRequest {
                    base_revision: rev,
                    expected_digests: digests,
                    summary: "字幕文言の更新".into(),
                    rationale: "注釈への対応".into(),
                    annotation_ids: vec![annotation_id.clone()],
                    operations: vec![Edit::Caption {
                        row: 0,
                        id: "sub_104".into(),
                        speaker: "話者A".into(),
                        text: "ボス戦開始".into(),
                    }],
                })
                .unwrap();
            assert_eq!(proposal.status, ProposalStatus::Draft);
            let id = proposal.id.clone();
            let ev_id = mcp
                .record_verification(
                    &id,
                    VerificationStatus::Pass,
                    vec![VerificationCheckResult {
                        kind: "subtitle_check".into(),
                        status: VerificationStatus::Pass,
                        detail: "ok".into(),
                        metrics: BTreeMap::new(),
                    }],
                    vec![12_220_000],
                )
                .unwrap()
                .id
                .clone();
            let submitted = mcp
                .submit_proposal_for_review(&id, &ev_id, "確認してください", vec![12_220_000])
                .unwrap();
            assert_eq!(submitted.status, ProposalStatus::PendingReview);
            id
        };

        assert_eq!(session.revision().number, RevisionNumber(1));
        assert_eq!(session.project().captions[0].text, "ボス戦");
        assert!(!session.history().can_undo());

        let outcome = HumanReviewController::new(&mut session)
            .accept_proposal(&proposal_id)
            .unwrap();
        assert_eq!(outcome.committed_revision.number, RevisionNumber(2));
        assert_eq!(outcome.applied_targets, vec![EditTarget::Caption(0)]);
        assert_eq!(outcome.resolved_annotations, vec![annotation_id.clone()]);
        assert_eq!(session.project().captions[0].text, "ボス戦開始");
        assert!(session.history().can_undo());
        assert_eq!(session.annotations()[0].status, AnnotationStatus::Resolved);

        let undone = HumanReviewController::new(&mut session).undo().unwrap();
        assert!(
            matches!(undone, Some((rev, EditTarget::Caption(0))) if rev.number == RevisionNumber(3))
        );
        assert_eq!(session.project().captions[0].text, "ボス戦");
    }

    #[test]
    fn atomic_validation_failure_does_not_mutate_project_or_history() {
        let mut session = sample_session();
        let mut mcp = McpProposalService::new(&mut session);
        let rev = mcp.current_revision().number;
        let digests = mcp.expected_digests_for(&["sub_104"], &[]);
        let err = mcp
            .propose_edits(ProposeEditsRequest {
                base_revision: rev,
                expected_digests: digests,
                summary: "一部無効な束".into(),
                rationale: "原子的失敗テスト".into(),
                annotation_ids: Vec::new(),
                operations: vec![
                    Edit::Caption {
                        row: 0,
                        id: "sub_104".into(),
                        speaker: "話者A".into(),
                        text: "変更されないはず".into(),
                    },
                    Edit::Clip(Some(ClipRange {
                        source_start_us: 10 * SECOND,
                        source_end_us: 5 * SECOND,
                    })),
                ],
            })
            .unwrap_err();
        assert_eq!(err.code(), "VALIDATION_FAILED");
        assert!(matches!(
            err,
            ProposalError::ValidationFailed {
                operation_index: 1,
                ..
            }
        ));
        assert_eq!(session.revision().number, RevisionNumber(1));
        assert_eq!(session.project().captions[0].text, "ボス戦");
        assert!(session.proposals().is_empty());
        assert!(!session.history().can_undo());
    }

    #[test]
    fn stale_proposal_is_rejected_with_stale_reference_and_marked_superseded() {
        let mut session = sample_session();
        let proposal_id = {
            let mut mcp = McpProposalService::new(&mut session);
            let rev = mcp.current_revision().number;
            let digests = mcp.expected_digests_for(&["sub_104"], &[]);
            let id = mcp
                .propose_edits(ProposeEditsRequest {
                    base_revision: rev,
                    expected_digests: digests,
                    summary: "字幕更新".into(),
                    rationale: "提案".into(),
                    annotation_ids: Vec::new(),
                    operations: vec![Edit::Caption {
                        row: 0,
                        id: "sub_104".into(),
                        speaker: "話者A".into(),
                        text: "ボス戦開始".into(),
                    }],
                })
                .unwrap()
                .id
                .clone();
            let ev = mcp
                .record_verification(&id, VerificationStatus::Pass, Vec::new(), Vec::new())
                .unwrap()
                .id
                .clone();
            mcp.submit_proposal_for_review(&id, &ev, "確認", Vec::new())
                .unwrap();
            id
        };

        let mut ui = HumanReviewController::new(&mut session);
        let direct = ui
            .apply_direct_edit(Edit::Caption {
                row: 0,
                id: "sub_104".into(),
                speaker: "話者A".into(),
                text: "ボス戦・前半".into(),
            })
            .unwrap()
            .unwrap();
        assert_eq!(direct.0.number, RevisionNumber(2));

        let err = ui.accept_proposal(&proposal_id).unwrap_err();
        assert_eq!(err.code(), "STALE_REFERENCE");
        assert_eq!(session.revision().number, RevisionNumber(2));
        assert_eq!(session.project().captions[0].text, "ボス戦・前半");
        assert_eq!(
            session.proposal(&proposal_id).unwrap().status,
            ProposalStatus::Superseded
        );
    }

    #[test]
    fn mcp_tool_list_never_exposes_accept() {
        assert_eq!(McpProposalService::exposed_tools().len(), 17);
        assert!(
            !McpProposalService::exposed_tools()
                .iter()
                .any(|tool| tool.contains("accept") || tool.contains("approve"))
        );
    }

    #[test]
    fn caption_timing_and_audio_gain_edits_support_digest_and_undo() {
        use crate::project::Track;
        use crate::proposal::{db_to_linear_gain, linear_gain_to_db};

        let mut project = Project::new(
            "recording.mp4".into(),
            vec![Track {
                path: "voice.wav".into(),
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )
        .unwrap();
        project.captions.push(Caption {
            id: "sub_104".into(),
            start_us: 12_220_000,
            end_us: 13_980_000,
            speaker: "話者A".into(),
            text: "ボス戦".into(),
        });
        let mut session = EditingSession::new(project, DURATION);
        let initial_digest = session.revision().state_digest.clone();
        let target_gain = db_to_linear_gain(-3.0).unwrap();
        assert!((linear_gain_to_db(target_gain) - (-3.0)).abs() < 1e-6);
        assert!(db_to_linear_gain(20.0).is_err());

        let proposal_id = {
            let mut mcp = McpProposalService::new(&mut session);
            let rev = mcp.current_revision().number;
            let digests = mcp.expected_digests_for(&["sub_104"], &["voice"]);
            let id = mcp
                .propose_edits(ProposeEditsRequest {
                    base_revision: rev,
                    expected_digests: digests,
                    summary: "字幕時刻とゲイン調整".into(),
                    rationale: "立ち上がり合わせと音割れ抑制".into(),
                    annotation_ids: Vec::new(),
                    operations: vec![
                        Edit::CaptionTiming {
                            row: 0,
                            id: "sub_104".into(),
                            start_us: 12_520_000,
                            end_us: 13_980_000,
                        },
                        Edit::AudioTrackGain {
                            track_index: 0,
                            track_name: "voice".into(),
                            gain: target_gain,
                        },
                    ],
                })
                .unwrap()
                .id
                .clone();
            let staged = mcp.preview_proposal(&id).unwrap();
            assert_eq!(staged.captions[0].start_us, 12_520_000);
            assert!((staged.audio[0].gain - target_gain).abs() < 1e-9);
            let ev = mcp
                .record_verification(&id, VerificationStatus::Pass, Vec::new(), Vec::new())
                .unwrap()
                .id
                .clone();
            mcp.submit_proposal_for_review(&id, &ev, "確認", Vec::new())
                .unwrap();
            id
        };

        let outcome = HumanReviewController::new(&mut session)
            .accept_proposal(&proposal_id)
            .unwrap();
        assert_eq!(
            outcome.applied_targets,
            vec![EditTarget::Caption(0), EditTarget::AudioTrack(0)]
        );
        assert_ne!(session.revision().state_digest, initial_digest);
        assert_eq!(session.project().captions[0].start_us, 12_520_000);
        assert!((session.project().audio[0].gain - target_gain).abs() < 1e-9);

        let mut ui = HumanReviewController::new(&mut session);
        assert!(matches!(
            ui.undo().unwrap(),
            Some((_, EditTarget::AudioTrack(0)))
        ));
        assert!(matches!(
            ui.undo().unwrap(),
            Some((_, EditTarget::Caption(0)))
        ));
        assert_eq!(session.project().captions[0].start_us, 12_220_000);
        assert_eq!(session.project().audio[0].gain, 1.0);
        assert_eq!(session.revision().state_digest, initial_digest);
    }
}
