//! MCP tool definitions and dispatcher.
//!
//! Imports [`McpProposalService`] instead of `HumanReviewController` so no MCP tool can
//! accept or reject a proposal at compile time.

use crate::{
    cache::SessionRuntime,
    jobs::handle_run_local_media_job,
    media::{
        self, CompareFramesParams, FrameInspectParams, ImageFormat, LOUDNESS_STANDARD,
        LoudnessParams, TimeBasis, VideoProbeInfo, WaveformParams,
    },
    ops::translate_operations,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use meditor_core::{
    caption_overlay::CaptionIntervalIndex,
    export::ExportSettings,
    history::RollbackPolicy,
    project::{CanvasAspect, Project},
    proposal::{
        AnnotationId, DataDisclosurePolicy, EvidenceId, ExpectedDigests, ExportApprovalMode,
        McpProposalService, ProposalError, ProposalId, ProposeEditsRequest, ProposeRollbackRequest,
        RequestExportRequest, RevisionNumber, UpdateProposalRequest, VerificationCheckResult,
        VerificationStatus, compute_caption_digest, compute_track_digest, linear_gain_to_db,
    },
};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::{SystemTime, UNIX_EPOCH},
};

const DEFAULT_PAGE_LIMIT: usize = 100;
const MAX_PAGE_LIMIT: usize = 200;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ToolCallOutput {
    pub content: Vec<Value>,
    #[serde(rename = "isError")]
    pub is_error: bool,
}

impl ToolCallOutput {
    pub fn ok_json(payload: Value) -> Self {
        Self {
            content: vec![json!({
                "type": "text",
                "text": serde_json::to_string(&payload).expect("json payload serializes"),
            })],
            is_error: false,
        }
    }

    pub fn ok_image_and_json(image_bytes: &[u8], mime_type: &str, payload: Value) -> Self {
        Self {
            content: vec![
                json!({
                    "type": "image",
                    "data": BASE64.encode(image_bytes),
                    "mimeType": mime_type,
                }),
                json!({
                    "type": "text",
                    "text": serde_json::to_string(&payload).expect("json payload serializes"),
                }),
            ],
            is_error: false,
        }
    }

    pub fn err_json(error: ToolError) -> Self {
        let mut obj = Map::new();
        obj.insert("code".into(), json!(error.code));
        obj.insert("message".into(), json!(error.message));
        for (k, v) in error.details {
            obj.insert(k, v);
        }
        let payload = json!({ "error": Value::Object(obj) });
        Self {
            content: vec![json!({
                "type": "text",
                "text": serde_json::to_string(&payload).expect("error payload serializes"),
            })],
            is_error: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct ToolError {
    pub code: &'static str,
    pub message: String,
    pub details: Map<String, Value>,
}

impl ToolError {
    pub fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: Map::new(),
        }
    }

    pub fn with_detail(mut self, key: impl Into<String>, value: Value) -> Self {
        self.details.insert(key.into(), value);
        self
    }

    pub fn from_proposal_error(err: ProposalError) -> Self {
        match err {
            ProposalError::StaleReference {
                expected_revision,
                current_revision,
                changed_targets,
            } => Self::new(
                "STALE_REFERENCE",
                "参照した編集版または対象要素が変更されています。最新の状態を再知覚してから提案し直してください。",
            )
            .with_detail("expected_revision", json!(expected_revision.0))
            .with_detail("current_revision", json!(current_revision.0))
            .with_detail("changed_targets", json!(changed_targets))
            .with_detail(
                "recovery_hint",
                json!(format!(
                    "inspect_project_state と read_timeline_window で revision {} を取得してください。",
                    current_revision.0
                )),
            ),
            ProposalError::ValidationFailed {
                operation_index,
                reason,
            } => Self::new("VALIDATION_FAILED", reason)
                .with_detail("operation_index", json!(operation_index)),
            ProposalError::InvalidTransition {
                proposal_id,
                from,
                action,
            } => Self::new(
                "INVALID_TRANSITION",
                format!("提案 {} は状態 {:?} のため {} を実行できません", proposal_id.0, from, action),
            )
            .with_detail("proposal_id", json!(proposal_id.0)),
            ProposalError::VerificationRequired { proposal_id } => Self::new(
                "VERIFICATION_REQUIRED",
                format!(
                    "提案 {} をレビュー提出する前に verify_proposal を合格させる必要があります",
                    proposal_id.0
                ),
            )
            .with_detail("proposal_id", json!(proposal_id.0)),
            ProposalError::ProposalNotFound(id) => {
                Self::new("PROPOSAL_NOT_FOUND", format!("編集提案が見つかりません: {}", id.0))
                    .with_detail("proposal_id", json!(id.0))
            }
            ProposalError::DependencyConflict {
                target_history_entry_id,
                impacted_descendants,
                requires_explicit_confirmation,
            } => Self::new(
                "DEPENDENCY_CONFLICT",
                format!(
                    "履歴 {target_history_entry_id} の差し戻しには依存する後続変更が {} 件あるため確認が必要です",
                    impacted_descendants.len()
                ),
            )
            .with_detail("target_history_entry_id", json!(target_history_entry_id))
            .with_detail("impacted_descendants", json!(impacted_descendants))
            .with_detail(
                "requires_explicit_confirmation",
                json!(requires_explicit_confirmation),
            ),
            ProposalError::HistoryEntryNotFound(id) => {
                Self::new("VALIDATION_FAILED", format!("作業履歴の変更 ID が見つかりません: {id}"))
                    .with_detail("target_history_entry_id", json!(id))
            }
            ProposalError::ExportJobNotFound(id) => Self::new(
                "VALIDATION_FAILED",
                format!("書き出しジョブが見つかりません: {}", id.0),
            )
            .with_detail("export_job_id", json!(id.0)),
        }
    }
}

/// Matches [`McpProposalService::EXPOSED_TOOLS`]; never exposes `accept_proposal`.
pub fn tool_definitions() -> Vec<Value> {
    vec![
        tool_def(
            "inspect_project_state",
            "Inspect project overview, current committed revision, state digest, tracks, clip, subtitle count, and pending proposals.",
            json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "include_tracks": { "type": "boolean", "default": true },
                    "include_pending_proposals": { "type": "boolean", "default": true }
                }
            }),
        ),
        tool_def(
            "read_timeline_window",
            "Read clips, subtitles, and audio track settings overlapping a timeline range for the committed state or a staged proposal.",
            json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "target": target_schema(),
                    "range_us": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                    "include": { "type": "array", "items": { "type": "string" } },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 100 },
                    "cursor": { "type": "string" }
                }
            }),
        ),
        tool_def(
            "read_transcription",
            "Search and read timestamped utterances (v1/v2 caption-backed) with optional speaker, query, and range filters.",
            json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "source_audio_id": { "type": "string" },
                    "source_range_us": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                    "speaker": { "type": "string" },
                    "query": { "type": "string" },
                    "include_word_timestamps": { "type": "boolean", "default": false },
                    "limit": { "type": "integer", "minimum": 1, "maximum": 200, "default": 100 },
                    "cursor": { "type": "string" }
                }
            }),
        ),
        tool_def(
            "inspect_video_frame",
            "Extract one frame or a contact sheet (1-9 timestamps, default 640px JPEG) with optional burned subtitles and visual stats.",
            json!({
                "type": "object",
                "required": ["timestamps_us"],
                "properties": {
                    "project_id": { "type": "string" },
                    "target": target_schema(),
                    "time_basis": { "type": "string", "enum": ["timeline", "source"], "default": "timeline" },
                    "timestamps_us": { "type": "array", "items": { "type": "integer" }, "minItems": 1, "maxItems": 9 },
                    "width": { "type": "integer", "minimum": 64, "maximum": 1280, "default": 640 },
                    "format": { "type": "string", "enum": ["jpeg", "webp", "png"], "default": "jpeg" },
                    "quality": { "type": "integer", "minimum": 1, "maximum": 100, "default": 78 },
                    "render_subtitles": { "type": "boolean", "default": true },
                    "apply_canvas": { "type": "boolean", "default": true },
                    "show_guides": { "type": "boolean", "default": false },
                    "layout": { "type": "string", "enum": ["single", "contact_sheet"] }
                }
            }),
        ),
        tool_def(
            "measure_audio_loudness",
            "Measure ITU-R BS.1770-4 / EBU R128 integrated LUFS, true peak, LRA, sample peak, noise floor, and clipping spans via FFmpeg.",
            json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "target": target_schema(),
                    "time_basis": { "type": "string", "enum": ["timeline", "source"], "default": "timeline" },
                    "range_us": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                    "scope": {
                        "oneOf": [
                            { "type": "string" },
                            { "type": "array", "items": { "type": "string" }, "minItems": 1 }
                        ]
                    },
                    "include_short_term_series": { "type": "boolean", "default": false },
                    "series_step_ms": { "type": "integer", "minimum": 200, "default": 1000 },
                    "clipping_threshold_dbtp": { "type": "number", "default": -0.3 }
                }
            }),
        ),
        tool_def(
            "analyze_waveform_and_speech",
            "Decode audio via FFmpeg to s16le and compute downsampled waveform envelope (<=200 bins), silence/speech onset segments, and subtitle onset deltas.",
            json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "target": target_schema(),
                    "time_basis": { "type": "string", "enum": ["timeline", "source"], "default": "timeline" },
                    "range_us": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                    "track_id": { "type": "string", "default": "mix" },
                    "bin_ms": { "type": "integer", "minimum": 10, "maximum": 500, "default": 25 },
                    "silence_threshold_dbfs": { "type": "number", "default": -45.0 },
                    "min_silence_ms": { "type": "integer", "minimum": 10, "default": 300 },
                    "compare_subtitle_ids": { "type": "array", "items": { "type": "string" } }
                }
            }),
        ),
        tool_def(
            "read_annotations",
            "Read human review annotations and their auto-attached settings/observation context.",
            json!({
                "type": "object",
                "properties": {
                    "project_id": { "type": "string" },
                    "status": { "type": "string", "enum": ["open", "all"], "default": "open" },
                    "annotation_ids": { "type": "array", "items": { "type": "string" } }
                }
            }),
        ),
        tool_def(
            "propose_edits",
            "Atomically validate and stage a bundle of edit operations as a draft proposal without mutating the committed revision.",
            json!({
                "type": "object",
                "required": ["base_revision", "expected_digests", "operations"],
                "properties": {
                    "project_id": { "type": "string" },
                    "base_revision": { "type": "integer", "minimum": 1 },
                    "expected_digests": { "type": "object" },
                    "summary": { "type": "string" },
                    "rationale": { "type": "string" },
                    "annotation_ids": { "type": "array", "items": { "type": "string" } },
                    "operations": { "type": "array", "items": { "type": "object" }, "minItems": 1 }
                }
            }),
        ),
        tool_def(
            "update_proposal",
            "Replace operations of an existing draft proposal after re-checking reference freshness and atomic validity.",
            json!({
                "type": "object",
                "required": ["proposal_id", "base_revision", "expected_digests", "operations"],
                "properties": {
                    "project_id": { "type": "string" },
                    "proposal_id": { "type": "string" },
                    "base_revision": { "type": "integer", "minimum": 1 },
                    "expected_digests": { "type": "object" },
                    "rationale": { "type": "string" },
                    "operations": { "type": "array", "items": { "type": "object" }, "minItems": 1 }
                }
            }),
        ),
        tool_def(
            "discard_proposal",
            "Discard an open (draft or pending_review) proposal without changing committed state.",
            json!({
                "type": "object",
                "required": ["proposal_id"],
                "properties": {
                    "project_id": { "type": "string" },
                    "proposal_id": { "type": "string" },
                    "reason": { "type": "string" }
                }
            }),
        ),
        tool_def(
            "propose_rollback",
            "Analyze EditHistory dependencies for a target history entry and optionally stage a rollback proposal without applying it directly.",
            json!({
                "type": "object",
                "required": ["base_revision", "target_history_entry_id"],
                "properties": {
                    "project_id": { "type": "string" },
                    "base_revision": { "type": "integer", "minimum": 1 },
                    "target_history_entry_id": { "type": "string" },
                    "dependency_policy": {
                        "type": "string",
                        "enum": ["inspect_only", "preserve_independent", "cascade_with_confirmation"],
                        "default": "inspect_only"
                    },
                    "confirm_cascade": { "type": "boolean", "default": false }
                }
            }),
        ),
        tool_def(
            "run_local_media_job",
            "Run local transcription (whisper-cli), speaker diarization (sherpa-onnx), audio source separation (sherpa-onnx spleeter), or proxy generation on the local machine; separate_audio reports UNSUPPORTED when no separation backend is configured.",
            json!({
                "type": "object",
                "required": ["job_kind"],
                "properties": {
                    "project_id": { "type": "string" },
                    "base_revision": { "type": "integer", "minimum": 1 },
                    "job_kind": { "type": "string", "enum": ["transcribe", "diarize", "generate_proxy", "separate_audio"] },
                    "target_track_id": { "type": "string" },
                    "time_basis": { "type": "string", "enum": ["timeline", "source"], "default": "timeline" },
                    "range_us": { "type": "array", "items": { "type": "integer" }, "minItems": 2, "maxItems": 2 },
                    "overlap_policy": { "type": "string", "enum": ["ask", "keep_edited_subtitles", "replace_all"], "default": "ask" },
                    "engine_path": { "type": "string" },
                    "model_path": { "type": "string" },
                    "diarize_engine_path": { "type": "string" },
                    "segmentation_model_path": { "type": "string" },
                    "embedding_model_path": { "type": "string" },
                    "num_speakers": { "type": "integer", "minimum": 1 },
                    "cluster_threshold": { "type": "number", "minimum": 0.0, "maximum": 1.0 },
                    "speaker_names": { "type": "array", "items": { "type": "string" } },
                    "separation_engine_path": { "type": "string" },
                    "vocals_model_path": { "type": "string" },
                    "accompaniment_model_path": { "type": "string" },
                    "output_dir": { "type": "string" },
                    "width": { "type": "integer", "minimum": 160, "maximum": 1920, "default": 640 },
                    "crf": { "type": "integer", "minimum": 14, "maximum": 40, "default": 28 },
                    "output_path": { "type": "string" }
                }
            }),
        ),
        tool_def(
            "request_export",
            "Lock a committed revision and resolved settings for MP4 export; defaults to confirm_before_export (human-only approval). Rejects proposal targets.",
            json!({
                "type": "object",
                "required": ["committed_revision"],
                "properties": {
                    "project_id": { "type": "string" },
                    "committed_revision": { "type": "integer", "minimum": 1 },
                    "output_path": { "type": "string" },
                    "preset": { "type": "string", "enum": ["standard", "high", "compact"], "default": "standard" },
                    "aspect_ratio": { "type": "string", "enum": ["source", "16:9", "9:16"], "default": "source" },
                    "burn_subtitles": { "type": "boolean", "default": true },
                    "approval_mode": { "type": "string", "enum": ["confirm_before_export", "export_immediately"], "default": "confirm_before_export" }
                }
            }),
        ),
        tool_def(
            "verify_proposal",
            "Re-measure a staged proposal against the committed revision using real FFmpeg rendering and attach verification evidence.",
            json!({
                "type": "object",
                "required": ["proposal_id"],
                "properties": {
                    "project_id": { "type": "string" },
                    "proposal_id": { "type": "string" },
                    "checks": { "type": "array", "items": { "type": "object" } }
                }
            }),
        ),
        tool_def(
            "compare_proposal_frames",
            "Render side-by-side Before (committed) and After (proposal) frames for 1-4 timestamps with visual and subtitle diff metrics.",
            json!({
                "type": "object",
                "required": ["proposal_id", "timestamps_us"],
                "properties": {
                    "project_id": { "type": "string" },
                    "proposal_id": { "type": "string" },
                    "timestamps_us": { "type": "array", "items": { "type": "integer" }, "minItems": 1, "maxItems": 4 },
                    "width": { "type": "integer", "minimum": 64, "maximum": 1280, "default": 640 },
                    "format": { "type": "string", "enum": ["jpeg", "webp", "png"], "default": "jpeg" },
                    "quality": { "type": "integer", "minimum": 1, "maximum": 100, "default": 78 },
                    "render_subtitles": { "type": "boolean", "default": true },
                    "apply_canvas": { "type": "boolean", "default": true }
                }
            }),
        ),
        tool_def(
            "submit_proposal_for_review",
            "Submit a verified draft proposal with its evidence to the human review queue (pending_review).",
            json!({
                "type": "object",
                "required": ["proposal_id", "evidence_id"],
                "properties": {
                    "project_id": { "type": "string" },
                    "proposal_id": { "type": "string" },
                    "evidence_id": { "type": "string" },
                    "review_note": { "type": "string" },
                    "focus_timestamps_us": { "type": "array", "items": { "type": "integer" } }
                }
            }),
        ),
        tool_def(
            "get_review_status",
            "Query the current lifecycle status and human review decision of a proposal.",
            json!({
                "type": "object",
                "required": ["proposal_id"],
                "properties": {
                    "project_id": { "type": "string" },
                    "proposal_id": { "type": "string" }
                }
            }),
        ),
    ]
}

fn tool_def(name: &str, description: &str, input_schema: Value) -> Value {
    json!({
        "name": name,
        "description": description,
        "inputSchema": input_schema,
    })
}

fn target_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "kind": { "type": "string", "enum": ["committed", "proposal"] },
            "proposal_id": { "type": "string" }
        },
        "default": { "kind": "committed" }
    })
}

pub fn dispatch_tool(
    project_id: &str,
    video_info: &VideoProbeInfo,
    policy: DataDisclosurePolicy,
    mcp: &mut McpProposalService<'_>,
    name: &str,
    args: &Value,
) -> ToolCallOutput {
    dispatch_tool_with_runtime(project_id, video_info, policy, mcp, None, name, args)
}

pub fn dispatch_tool_with_runtime(
    project_id: &str,
    video_info: &VideoProbeInfo,
    policy: DataDisclosurePolicy,
    mcp: &mut McpProposalService<'_>,
    runtime: Option<&mut SessionRuntime>,
    name: &str,
    args: &Value,
) -> ToolCallOutput {
    if let Some(requested_project_id) = args.get("project_id").and_then(Value::as_str)
        && requested_project_id != project_id
    {
        return ToolCallOutput::err_json(
            ToolError::new(
                "VALIDATION_FAILED",
                format!(
                    "指定された project_id ({requested_project_id}) はロード中のプロジェクト ({project_id}) と一致しません"
                ),
            )
            .with_detail("active_project_id", json!(project_id)),
        );
    }

    match name {
        "inspect_project_state" => handle_inspect_project_state(project_id, video_info, mcp, args),
        "read_timeline_window" => handle_read_timeline_window(mcp, runtime, args),
        "read_transcription" => handle_read_transcription(policy, mcp, runtime, args),
        "inspect_video_frame" => handle_inspect_video_frame(policy, mcp, runtime, args),
        "measure_audio_loudness" => handle_measure_audio_loudness(policy, mcp, runtime, args),
        "analyze_waveform_and_speech" => {
            handle_analyze_waveform_and_speech(policy, mcp, runtime, args)
        }
        "read_annotations" => handle_read_annotations(mcp, args),
        "propose_edits" => handle_propose_edits(mcp, args),
        "update_proposal" => handle_update_proposal(mcp, args),
        "discard_proposal" => handle_discard_proposal(mcp, args),
        "propose_rollback" => handle_propose_rollback(mcp, args),
        "run_local_media_job" => handle_run_local_media_job(mcp, args),
        "request_export" => handle_request_export(mcp, args),
        "verify_proposal" => handle_verify_proposal(policy, mcp, runtime, args),
        "compare_proposal_frames" => handle_compare_proposal_frames(policy, mcp, args),
        "submit_proposal_for_review" => handle_submit_proposal_for_review(mcp, args),
        "get_review_status" => handle_get_review_status(mcp, args),
        other => ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            format!("未対応の MCP ツールです: {other}"),
        )),
    }
}

#[derive(Clone, Debug)]
enum TargetSpec {
    Committed,
    Proposal(ProposalId),
}

fn parse_target(args: &Value) -> Result<TargetSpec, ToolError> {
    let Some(target) = args.get("target") else {
        return Ok(TargetSpec::Committed);
    };
    if target.is_null() {
        return Ok(TargetSpec::Committed);
    }
    let kind = target.get("kind").and_then(Value::as_str).ok_or_else(|| {
        ToolError::new(
            "VALIDATION_FAILED",
            "target.kind は committed または proposal で指定してください",
        )
    })?;
    match kind {
        "committed" => Ok(TargetSpec::Committed),
        "proposal" => {
            let id = target
                .get("proposal_id")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| {
                    ToolError::new(
                        "VALIDATION_FAILED",
                        "target.kind が proposal の場合は target.proposal_id が必須です",
                    )
                })?;
            Ok(TargetSpec::Proposal(ProposalId(id.to_owned())))
        }
        other => Err(ToolError::new(
            "VALIDATION_FAILED",
            format!("不正な target.kind です: {other}"),
        )),
    }
}

fn resolve_target_project<'a>(
    mcp: &'a McpProposalService<'_>,
    target: &TargetSpec,
) -> Result<Cow<'a, Project>, ToolError> {
    match target {
        TargetSpec::Committed => Ok(Cow::Borrowed(mcp.project())),
        TargetSpec::Proposal(id) => mcp
            .resolve_project(Some(id))
            .map(Cow::Owned)
            .map_err(ToolError::from_proposal_error),
    }
}

fn caption_index_for_target<'a>(
    mcp: &McpProposalService<'_>,
    target: &TargetSpec,
    project: &Project,
    runtime: Option<&'a mut SessionRuntime>,
) -> Cow<'a, CaptionIntervalIndex> {
    match (target, runtime) {
        (TargetSpec::Committed, Some(rt)) => {
            let digest = &mcp.current_revision().state_digest;
            Cow::Borrowed(rt.caption_index_for(digest, &project.captions))
        }
        _ => Cow::Owned(CaptionIntervalIndex::build(&project.captions)),
    }
}

fn target_json(target: &TargetSpec) -> Value {
    match target {
        TargetSpec::Committed => json!({ "kind": "committed" }),
        TargetSpec::Proposal(id) => json!({ "kind": "proposal", "proposal_id": id.0 }),
    }
}

fn parse_time_basis(args: &Value) -> Result<TimeBasis, ToolError> {
    match args.get("time_basis").and_then(Value::as_str) {
        None | Some("timeline") => Ok(TimeBasis::Timeline),
        Some("source") => Ok(TimeBasis::Source),
        Some(other) => Err(ToolError::new(
            "VALIDATION_FAILED",
            format!("不正な time_basis です: {other} (timeline / source のみ対応)"),
        )),
    }
}

pub(crate) fn parse_range_us(args: &Value, field: &str) -> Result<Option<[i64; 2]>, ToolError> {
    let Some(val) = args.get(field) else {
        return Ok(None);
    };
    if val.is_null() {
        return Ok(None);
    }
    let arr = val.as_array().ok_or_else(|| {
        ToolError::new(
            "VALIDATION_FAILED",
            format!("{field} は [start_us, end_us] 配列で指定してください"),
        )
    })?;
    if arr.len() != 2 {
        return Err(ToolError::new(
            "VALIDATION_FAILED",
            format!("{field} は 2 要素 [start_us, end_us] で指定してください"),
        ));
    }
    let start = arr[0].as_i64().ok_or_else(|| {
        ToolError::new(
            "VALIDATION_FAILED",
            format!("{field}[0] は整数マイクロ秒です"),
        )
    })?;
    let end = arr[1].as_i64().ok_or_else(|| {
        ToolError::new(
            "VALIDATION_FAILED",
            format!("{field}[1] は整数マイクロ秒です"),
        )
    })?;
    if start < 0 || start >= end {
        return Err(ToolError::new(
            "OUT_OF_BOUNDS",
            format!("{field} [{start}, {end}) は 0 <= start < end の半開区間にしてください"),
        ));
    }
    Ok(Some([start, end]))
}

fn handle_inspect_project_state(
    project_id: &str,
    video_info: &VideoProbeInfo,
    mcp: &McpProposalService<'_>,
    args: &Value,
) -> ToolCallOutput {
    let include_tracks = args
        .get("include_tracks")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let include_pending = args
        .get("include_pending_proposals")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let project = mcp.project();
    let duration_us = mcp.duration_us();
    let playback_range = project.playback_range(duration_us);
    let timeline_duration_us = project.timeline_duration_us(duration_us);
    let effective_clips = project.effective_video_clips(duration_us);
    let revision = mcp.current_revision();

    let tracks: Vec<Value> = if include_tracks {
        project
            .audio
            .iter()
            .enumerate()
            .map(|(index, track)| {
                json!({
                    "track_id": track.name,
                    "index": index,
                    "file": track.path.file_name().and_then(|s| s.to_str()).unwrap_or(""),
                    "offset_us": track.offset_us,
                    "gain": media::round_n(track.gain, 6),
                    "gain_db": media::round_n(linear_gain_to_db(track.gain), 2),
                    "muted": project.is_audio_track_muted(&track.name),
                    "digest": compute_track_digest(track).0,
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let video_tracks: Vec<Value> = if include_tracks {
        project
            .video_tracks
            .iter()
            .map(|vt| {
                json!({
                    "track_id": vt.id,
                    "name": vt.name,
                    "layer": vt.layer,
                    "muted": vt.muted,
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let clips_summary: Vec<Value> = effective_clips
        .iter()
        .map(|clip| {
            json!({
                "clip_id": clip.id,
                "track_id": clip.track_id,
                "source_start_us": clip.source_start_us,
                "source_end_us": clip.source_end_us,
                "timeline_start_us": clip.timeline_start_us,
                "timeline_end_us": clip.timeline_end_us(),
                "speed": clip.speed,
                "transform": clip.transform,
            })
        })
        .collect();

    let audio_clips_summary: Vec<Value> = project
        .audio_clips
        .iter()
        .map(|ac| {
            json!({
                "clip_id": ac.id,
                "track_id": ac.track_id,
                "source_start_us": ac.source_start_us,
                "source_end_us": ac.source_end_us,
                "timeline_start_us": ac.timeline_start_us,
                "timeline_end_us": ac.timeline_end_us(),
                "gain": media::round_n(ac.gain, 6),
                "gain_db": media::round_n(linear_gain_to_db(ac.gain), 2),
                "fade_in_us": ac.fade_in_us,
                "fade_out_us": ac.fade_out_us,
            })
        })
        .collect();

    let pending_proposals: Vec<Value> = if include_pending {
        mcp.proposals()
            .iter()
            .filter(|proposal| proposal.status.is_open())
            .map(|proposal| {
                json!({
                    "proposal_id": proposal.id.0,
                    "proposal_version": proposal.version,
                    "status": proposal.status,
                    "base_revision": proposal.base_revision.0,
                    "summary": proposal.summary,
                    "rollback_of": proposal.rollback_of,
                    "verified": proposal.evidence.as_ref().is_some_and(|e| e.proposal_version == proposal.version && e.overall_status != VerificationStatus::Fail),
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let history_entries: Vec<Value> = mcp
        .history_entries()
        .iter()
        .rev()
        .take(50)
        .map(|entry| {
            json!({
                "history_entry_id": entry.id,
                "revision": entry.revision,
                "actor": entry.actor,
                "summary": entry.summary,
                "rollback_of": entry.rollback_of,
            })
        })
        .collect();

    let video_name = project
        .video
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("");
    let (canvas_w, canvas_h) = project
        .canvas
        .output_dimensions(video_info.width, video_info.height);

    let mut warning_messages = Vec::new();
    if video_info.is_vfr {
        warning_messages.push(
            "可変フレームレート (VFR) 動画が検出されました。フレーム精度の検証は元動画または PTS 保証済みプロキシで行ってください。"
                .to_owned(),
        );
    }
    if video_info.has_edit_list {
        warning_messages.push(
            "MP4 編集リスト (elst) が検出されました。シーク時刻と書き出し時刻のズレに注意してください。"
                .to_owned(),
        );
    }

    let first_clip = effective_clips.first();
    ToolCallOutput::ok_json(json!({
        "project_id": project_id,
        "version": project.version(),
        "revision": revision.number.0,
        "state_digest": revision.state_digest.0,
        "source_duration_us": duration_us,
        "timeline_duration_us": timeline_duration_us,
        "video": {
            "file": video_name,
            "width": video_info.width,
            "height": video_info.height,
            "fps": media::round_n(video_info.fps, 3),
            "duration_us": video_info.duration_us,
            "is_vfr": video_info.is_vfr,
            "has_edit_list": video_info.has_edit_list,
            "has_proxy": !project.proxy.as_os_str().is_empty(),
            "has_audio_stream": video_info.has_audio_stream,
        },
        "warnings": {
            "vfr": video_info.is_vfr,
            "edit_list": video_info.has_edit_list,
            "messages": warning_messages,
        },
        "clip": {
            "clip_id": first_clip.map(|c| c.id.as_str()).unwrap_or("clip_01"),
            "source_start_us": first_clip.map(|c| c.source_start_us).unwrap_or(playback_range.source_start_us),
            "source_end_us": first_clip.map(|c| c.source_end_us).unwrap_or(playback_range.source_end_us),
            "timeline_start_us": first_clip.map(|c| c.timeline_start_us).unwrap_or(0),
            "timeline_end_us": first_clip.map(|c| c.timeline_end_us()).unwrap_or(playback_range.duration()),
            "explicit_trim": project.clip.is_some() || !project.video_clips.is_empty(),
        },
        "video_tracks": video_tracks,
        "clips": clips_summary,
        "audio_clips": audio_clips_summary,
        "tracks": tracks,
        "subtitle_count": project.captions.len(),
        "captions_use_source_time": project.captions_use_source_time,
        "subtitle_style": project.subtitle_style,
        "speaker_subtitle_style_count": project.speaker_subtitle_styles.len(),
        "subtitle_style_override_count": project.subtitle_style_overrides.len(),
        "canvas": {
            "width": canvas_w,
            "height": canvas_h,
            "aspect_ratio": project.canvas.aspect_ratio.as_str(),
            "aspect_mode": project.canvas.aspect_ratio.as_str(),
            "fit_mode": project.canvas.fit_mode,
            "crop_x": project.canvas.crop_x,
            "crop_y": project.canvas.crop_y,
            "background_color": project.canvas.background_color,
        },
        "processing_graph": {
            "node_count": project.processing_graph.nodes.len(),
            "connection_count": project.processing_graph.connections.len(),
        },
        "proxy_metadata": project.proxy_metadata,
        "history_entries": history_entries,
        "pending_proposals": pending_proposals,
    }))
}

fn handle_read_timeline_window(
    mcp: &McpProposalService<'_>,
    runtime: Option<&mut SessionRuntime>,
    args: &Value,
) -> ToolCallOutput {
    let target = match parse_target(args) {
        Ok(t) => t,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let project = match resolve_target_project(mcp, &target) {
        Ok(p) => p,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let duration_us = mcp.duration_us();
    let clip = project.playback_range(duration_us);
    let timeline_duration_us = project.timeline_duration_us(duration_us);
    let range_us = match parse_range_us(args, "range_us") {
        Ok(Some(r)) => r,
        Ok(None) => [0, timeline_duration_us],
        Err(e) => return ToolCallOutput::err_json(e),
    };

    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_PAGE_LIMIT, |n| {
            (n as usize).clamp(1, MAX_PAGE_LIMIT)
        });
    let offset = args
        .get("cursor")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);

    let include_set: BTreeSet<&str> = args
        .get("include")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect())
        .unwrap_or_else(|| {
            ["clips", "subtitles", "audio_settings", "filter_graph"]
                .into_iter()
                .collect()
        });

    let clips: Vec<Value> = if include_set.contains("clips") {
        project
            .effective_video_clips(duration_us)
            .into_iter()
            .filter(|c| c.timeline_start_us < range_us[1] && c.timeline_end_us() > range_us[0])
            .take(MAX_PAGE_LIMIT)
            .map(|c| {
                json!({
                    "clip_id": c.id,
                    "track_id": c.track_id,
                    "source_start_us": c.source_start_us,
                    "source_end_us": c.source_end_us,
                    "timeline_start_us": c.timeline_start_us,
                    "timeline_end_us": c.timeline_end_us(),
                    "speed": c.speed,
                    "transform": c.transform,
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let (subtitles, next_cursor) = if include_set.contains("subtitles") {
        let index = caption_index_for_target(mcp, &target, &project, runtime);
        let (q_start, q_end) = if project.captions_use_source_time {
            (
                range_us[0].saturating_add(clip.source_start_us),
                range_us[1].saturating_add(clip.source_start_us),
            )
        } else {
            (range_us[0], range_us[1])
        };
        let (page_rows, has_more) = index.overlapping_page(q_start, q_end, offset, limit);
        let page_end = offset.saturating_add(page_rows.len());
        let items: Vec<Value> = page_rows
            .into_iter()
            .filter_map(|row| {
                let caption = project.captions.get(row)?;
                let (tl_start, tl_end, src_start, src_end) =
                    media::caption_times(&project, clip, caption);
                let resolved_style = project.resolve_caption_style(caption);
                Some(json!({
                    "row": row,
                    "id": caption.id,
                    "speaker": caption.speaker,
                    "text": caption.text,
                    "start_us": tl_start,
                    "end_us": tl_end,
                    "source_start_us": src_start,
                    "source_end_us": src_end,
                    "digest": compute_caption_digest(caption).0,
                    "edited": project.edited_caption_ids.contains(&caption.id),
                    "style": resolved_style,
                }))
            })
            .collect();
        let next = if has_more {
            Some(page_end.to_string())
        } else {
            None
        };
        (items, next)
    } else {
        (Vec::new(), None)
    };

    let audio_settings: Vec<Value> = if include_set.contains("audio_settings") {
        project
            .audio
            .iter()
            .map(|track| {
                let track_clips: Vec<Value> = project
                    .audio_clips
                    .iter()
                    .filter(|ac| {
                        ac.track_id == track.name
                            && ac.timeline_start_us < range_us[1]
                            && ac.timeline_end_us() > range_us[0]
                    })
                    .take(MAX_PAGE_LIMIT)
                    .map(|ac| {
                        json!({
                            "clip_id": ac.id,
                            "source_start_us": ac.source_start_us,
                            "source_end_us": ac.source_end_us,
                            "timeline_start_us": ac.timeline_start_us,
                            "timeline_end_us": ac.timeline_end_us(),
                            "gain": media::round_n(ac.gain, 6),
                            "gain_db": media::round_n(linear_gain_to_db(ac.gain), 2),
                            "fade_in_us": ac.fade_in_us,
                            "fade_out_us": ac.fade_out_us,
                        })
                    })
                    .collect();
                json!({
                    "track_id": track.name,
                    "offset_us": track.offset_us,
                    "gain": media::round_n(track.gain, 6),
                    "gain_db": media::round_n(linear_gain_to_db(track.gain), 2),
                    "muted": project.is_audio_track_muted(&track.name) || track.gain == 0.0,
                    "digest": compute_track_digest(track).0,
                    "clips": track_clips,
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    let filter_graph: Vec<Value> = if include_set.contains("filter_graph") {
        project
            .processing_graph
            .nodes
            .iter()
            .take(MAX_PAGE_LIMIT)
            .map(|node| {
                let outgoing: Vec<Value> = project
                    .processing_graph
                    .connections
                    .iter()
                    .filter(|c| c.from_node_id == node.id)
                    .map(|c| {
                        json!({
                            "from_port": c.from_port,
                            "to_node_id": c.to_node_id,
                            "to_port": c.to_port,
                        })
                    })
                    .collect();
                json!({
                    "node_id": node.id,
                    "kind": node.kind,
                    "filter": node.filter,
                    "target_track_id": node.target_track_id,
                    "params": node.params,
                    "ffmpeg_expr": node.to_ffmpeg_filter().ok(),
                    "connections": outgoing,
                })
            })
            .collect()
    } else {
        Vec::new()
    };

    ToolCallOutput::ok_json(json!({
        "revision": mcp.current_revision().number.0,
        "target": target_json(&target),
        "range_us": range_us,
        "clips": clips,
        "subtitles": subtitles,
        "audio_settings": audio_settings,
        "filter_graph": filter_graph,
        "next_cursor": next_cursor,
    }))
}

fn handle_read_transcription(
    policy: DataDisclosurePolicy,
    mcp: &McpProposalService<'_>,
    runtime: Option<&mut SessionRuntime>,
    args: &Value,
) -> ToolCallOutput {
    if !policy.allow_transcription {
        return ToolCallOutput::err_json(ToolError::new(
            "POLICY_DENIED",
            "データ開示ポリシーにより文字起こし結果の外部開示が禁止されています。",
        ));
    }
    let source_range = match parse_range_us(args, "source_range_us") {
        Ok(r) => r,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let speaker_filter = args.get("speaker").and_then(Value::as_str);
    let query_filter = args.get("query").and_then(Value::as_str);
    let include_words = args
        .get("include_word_timestamps")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let limit = args
        .get("limit")
        .and_then(Value::as_u64)
        .map_or(DEFAULT_PAGE_LIMIT, |n| {
            (n as usize).clamp(1, MAX_PAGE_LIMIT)
        });
    let offset = args
        .get("cursor")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);

    let project = mcp.project();
    let clip = project.playback_range(mcp.duration_us());

    let to_utterance_json = |caption: &meditor_core::project::Caption| -> Value {
        let (tl_start, tl_end, src_start, src_end) = media::caption_times(project, clip, caption);
        let mut item = json!({
            "utterance_id": caption.id,
            "speaker": caption.speaker,
            "source_start_us": src_start,
            "source_end_us": src_end,
            "timeline_start_us": tl_start,
            "timeline_end_us": tl_end,
            "text": caption.text,
        });
        if include_words {
            item["words"] = json!([]);
        }
        item
    };

    let (utterances, has_more) = if let Some([r_start, r_end]) = source_range {
        let index = caption_index_for_target(mcp, &TargetSpec::Committed, project, runtime);
        let (q_start, q_end) = if project.captions_use_source_time {
            (r_start, r_end)
        } else {
            (
                r_start.saturating_sub(clip.source_start_us),
                r_end.saturating_sub(clip.source_start_us),
            )
        };
        if speaker_filter.is_none() && query_filter.is_none() {
            let (rows, more) = index.overlapping_page(q_start, q_end, offset, limit);
            let items = rows
                .into_iter()
                .filter_map(|row| project.captions.get(row).map(to_utterance_json))
                .collect();
            (items, more)
        } else {
            let mut items = Vec::with_capacity(limit);
            let mut seen = 0usize;
            let mut more = false;
            for row in index.overlapping_rows(q_start, q_end) {
                let Some(caption) = project.captions.get(row) else {
                    continue;
                };
                if let Some(speaker) = speaker_filter
                    && caption.speaker != speaker
                {
                    continue;
                }
                if let Some(query) = query_filter
                    && !caption.text.contains(query)
                {
                    continue;
                }
                if seen < offset {
                    seen += 1;
                } else if items.len() < limit {
                    items.push(to_utterance_json(caption));
                    seen += 1;
                } else {
                    more = true;
                    break;
                }
            }
            (items, more)
        }
    } else {
        let mut items = Vec::with_capacity(limit);
        let mut seen = 0usize;
        let mut more = false;
        for caption in &project.captions {
            if let Some(speaker) = speaker_filter
                && caption.speaker != speaker
            {
                continue;
            }
            if let Some(query) = query_filter
                && !caption.text.contains(query)
            {
                continue;
            }
            if seen < offset {
                seen += 1;
            } else if items.len() < limit {
                items.push(to_utterance_json(caption));
                seen += 1;
            } else {
                more = true;
                break;
            }
        }
        (items, more)
    };

    let end = offset.saturating_add(utterances.len());
    let next_cursor = if has_more {
        Some(end.to_string())
    } else {
        None
    };

    ToolCallOutput::ok_json(json!({
        "revision": mcp.current_revision().number.0,
        "utterances": utterances,
        "next_cursor": next_cursor,
        "note": "v1/v2 プロジェクトでは字幕エントリを文字起こし発話として参照しています（単語時刻は未保持）",
    }))
}

fn handle_inspect_video_frame(
    policy: DataDisclosurePolicy,
    mcp: &McpProposalService<'_>,
    runtime: Option<&mut SessionRuntime>,
    args: &Value,
) -> ToolCallOutput {
    if !policy.allow_video_frames {
        return ToolCallOutput::err_json(ToolError::new(
            "POLICY_DENIED",
            "プロジェクトのデータ開示ポリシーにより映像フレーム画像の外部開示が許可されていません。",
        ));
    }
    let target = match parse_target(args) {
        Ok(t) => t,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let project = match resolve_target_project(mcp, &target) {
        Ok(p) => p,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let time_basis = match parse_time_basis(args) {
        Ok(b) => b,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let Some(ts_arr) = args.get("timestamps_us").and_then(Value::as_array) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "timestamps_us は 1〜9 点の整数マイクロ秒配列で指定してください",
        ));
    };
    let mut timestamps_us = Vec::with_capacity(ts_arr.len());
    for v in ts_arr {
        let Some(ts) = v.as_i64() else {
            return ToolCallOutput::err_json(ToolError::new(
                "VALIDATION_FAILED",
                "timestamps_us の各要素は整数マイクロ秒で指定してください",
            ));
        };
        timestamps_us.push(ts);
    }
    let width = args
        .get("width")
        .and_then(Value::as_u64)
        .map_or(640, |w| w as u32);
    let format_raw = args.get("format").and_then(Value::as_str).unwrap_or("jpeg");
    let format = match ImageFormat::parse(format_raw) {
        Ok(f) => f,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new("VALIDATION_FAILED", err.to_string()));
        }
    };
    let quality = args
        .get("quality")
        .and_then(Value::as_u64)
        .map_or(78, |q| q.clamp(1, 100) as u8);
    let render_subtitles = args
        .get("render_subtitles")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let apply_canvas = args
        .get("apply_canvas")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let show_guides = args
        .get("show_guides")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let contact_sheet = match args.get("layout").and_then(Value::as_str) {
        Some("single") => false,
        Some("contact_sheet") => true,
        None => timestamps_us.len() > 1,
        Some(other) => {
            return ToolCallOutput::err_json(ToolError::new(
                "VALIDATION_FAILED",
                format!("不正な layout です: {other}"),
            ));
        }
    };

    let params = FrameInspectParams {
        time_basis,
        timestamps_us: &timestamps_us,
        width,
        format,
        quality,
        render_subtitles,
        apply_canvas,
        show_guides,
        contact_sheet,
    };
    let index = caption_index_for_target(mcp, &target, &project, runtime);
    match media::inspect_video_frames_indexed(&project, mcp.duration_us(), &params, Some(&index)) {
        Ok(output) => ToolCallOutput::ok_image_and_json(
            &output.image_bytes,
            output.mime_type,
            json!({
                "revision": mcp.current_revision().number.0,
                "target": target_json(&target),
                "layout": output.layout,
                "image_dimensions": {
                    "width": output.width,
                    "height": output.height,
                    "format": output.format,
                    "bytes": output.image_bytes.len(),
                },
                "frames": output.frames,
            }),
        ),
        Err(err) => ToolCallOutput::err_json(classify_media_error(err)),
    }
}

fn handle_measure_audio_loudness(
    policy: DataDisclosurePolicy,
    mcp: &McpProposalService<'_>,
    runtime: Option<&mut SessionRuntime>,
    args: &Value,
) -> ToolCallOutput {
    if !policy.allow_audio_metrics {
        return ToolCallOutput::err_json(ToolError::new(
            "POLICY_DENIED",
            "データ開示ポリシーにより音声計測値の外部開示が禁止されています。",
        ));
    }
    let target = match parse_target(args) {
        Ok(t) => t,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let project = match resolve_target_project(mcp, &target) {
        Ok(p) => p,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let time_basis = match parse_time_basis(args) {
        Ok(b) => b,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let range_us = match parse_range_us(args, "range_us") {
        Ok(r) => r,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let scopes: Vec<String> = match args.get("scope") {
        None | Some(Value::Null) => vec!["mix".to_owned()],
        Some(Value::String(s)) => vec![s.clone()],
        Some(Value::Array(arr)) if !arr.is_empty() => arr
            .iter()
            .filter_map(Value::as_str)
            .map(ToOwned::to_owned)
            .collect(),
        _ => {
            return ToolCallOutput::err_json(ToolError::new(
                "VALIDATION_FAILED",
                "scope は \"mix\" またはトラック名配列で指定してください",
            ));
        }
    };
    if scopes.is_empty() {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "scope は 1 件以上指定してください",
        ));
    }
    let include_series = args
        .get("include_short_term_series")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let series_step_ms = args
        .get("series_step_ms")
        .and_then(Value::as_i64)
        .unwrap_or(1000)
        .max(200);
    let clipping_threshold = args
        .get("clipping_threshold_dbtp")
        .and_then(Value::as_f64)
        .unwrap_or(-0.3);

    let effective_range =
        match media::resolve_range_us(&project, mcp.duration_us(), time_basis, range_us) {
            Ok((req, _src)) => req,
            Err(err) => return ToolCallOutput::err_json(classify_media_error(err)),
        };

    let mut measurements = Map::new();
    for scope in &scopes {
        let params = LoudnessParams {
            time_basis,
            range_us: Some(effective_range),
            scope,
            include_short_term_series: include_series,
            series_step_ms,
            clipping_threshold_dbtp: clipping_threshold,
        };
        match media::measure_audio_loudness_cached(
            &project,
            mcp.duration_us(),
            &params,
            runtime.as_deref(),
        ) {
            Ok(metrics) => {
                measurements.insert(scope.clone(), serde_json::to_value(metrics).unwrap());
            }
            Err(err) => return ToolCallOutput::err_json(classify_media_error(err)),
        }
    }

    ToolCallOutput::ok_json(json!({
        "revision": mcp.current_revision().number.0,
        "target": target_json(&target),
        "standard": LOUDNESS_STANDARD,
        "time_basis": time_basis,
        "range_us": effective_range,
        "clipping_threshold_dbtp": clipping_threshold,
        "measurements": Value::Object(measurements),
    }))
}

fn handle_analyze_waveform_and_speech(
    policy: DataDisclosurePolicy,
    mcp: &McpProposalService<'_>,
    mut runtime: Option<&mut SessionRuntime>,
    args: &Value,
) -> ToolCallOutput {
    if !policy.allow_audio_metrics {
        return ToolCallOutput::err_json(ToolError::new(
            "POLICY_DENIED",
            "データ開示ポリシーにより音声波形・発話解析の外部開示が禁止されています。",
        ));
    }
    let target = match parse_target(args) {
        Ok(t) => t,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let project = match resolve_target_project(mcp, &target) {
        Ok(p) => p,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let time_basis = match parse_time_basis(args) {
        Ok(b) => b,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let range_us = match parse_range_us(args, "range_us") {
        Ok(r) => r,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let track_id = args
        .get("track_id")
        .and_then(Value::as_str)
        .unwrap_or("mix");
    let bin_ms = args.get("bin_ms").and_then(Value::as_i64).unwrap_or(25);
    let silence_threshold = args
        .get("silence_threshold_dbfs")
        .and_then(Value::as_f64)
        .unwrap_or(-45.0);
    let min_silence_ms = args
        .get("min_silence_ms")
        .and_then(Value::as_i64)
        .unwrap_or(300);
    let compare_subtitle_ids: Vec<String> = args
        .get("compare_subtitle_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(ToOwned::to_owned)
                .collect()
        })
        .unwrap_or_default();

    let params = WaveformParams {
        time_basis,
        range_us,
        track_id,
        requested_bin_ms: bin_ms,
        silence_threshold_dbfs: silence_threshold,
        min_silence_ms,
        compare_subtitle_ids: &compare_subtitle_ids,
    };
    if !compare_subtitle_ids.is_empty()
        && matches!(target, TargetSpec::Committed)
        && let Some(rt) = runtime.as_deref_mut()
    {
        rt.ensure_caption_index(&mcp.current_revision().state_digest, &project.captions);
    }
    let cache_ref = runtime.as_deref();
    let owned_index: Option<CaptionIntervalIndex>;
    let caption_index: Option<&CaptionIntervalIndex> = if compare_subtitle_ids.is_empty() {
        None
    } else if matches!(target, TargetSpec::Committed)
        && let Some(idx) =
            cache_ref.and_then(|rt| rt.cached_caption_index(&mcp.current_revision().state_digest))
    {
        Some(idx)
    } else {
        owned_index = Some(CaptionIntervalIndex::build(&project.captions));
        owned_index.as_ref()
    };
    match media::analyze_waveform_and_speech_cached(
        &project,
        mcp.duration_us(),
        &params,
        cache_ref,
        caption_index,
    ) {
        Ok(analysis) => ToolCallOutput::ok_json(json!({
            "revision": mcp.current_revision().number.0,
            "target": target_json(&target),
            "track_id": analysis.track_id,
            "time_basis": analysis.time_basis,
            "range_us": analysis.range_us,
            "bin_ms": analysis.bin_ms,
            "bins": analysis.bins,
            "speech_segments": analysis.speech_segments,
            "silence_segments": analysis.silence_segments,
            "subtitle_alignment": analysis.subtitle_alignment,
        })),
        Err(err) => ToolCallOutput::err_json(classify_media_error(err)),
    }
}

fn handle_read_annotations(mcp: &McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let only_open = match args.get("status").and_then(Value::as_str) {
        None | Some("open") => true,
        Some("all") => false,
        Some(other) => {
            return ToolCallOutput::err_json(ToolError::new(
                "VALIDATION_FAILED",
                format!("不正な status です: {other} (open / all のみ対応)"),
            ));
        }
    };
    let id_filter: Option<BTreeSet<&str>> = args
        .get("annotation_ids")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_str).collect());

    let annotations: Vec<Value> = mcp
        .read_annotations(only_open)
        .into_iter()
        .filter(|ann| {
            id_filter
                .as_ref()
                .is_none_or(|ids| ids.contains(ann.id.0.as_str()))
        })
        .map(|ann| {
            json!({
                "annotation_id": ann.id.0,
                "base_revision": ann.base_revision.0,
                "status": ann.status,
                "target_ref": ann.target,
                "comment": ann.comment,
                "attached_context": ann.attached_context,
            })
        })
        .collect();

    ToolCallOutput::ok_json(json!({
        "revision": mcp.current_revision().number.0,
        "annotations": annotations,
    }))
}

fn parse_expected_digests(args: &Value) -> Result<ExpectedDigests, ToolError> {
    let Some(val) = args.get("expected_digests") else {
        return Err(ToolError::new(
            "VALIDATION_FAILED",
            "expected_digests が必須です",
        ));
    };
    serde_json::from_value(val.clone()).map_err(|err| {
        ToolError::new(
            "VALIDATION_FAILED",
            format!("expected_digests の形式が無効です: {err}"),
        )
    })
}

fn handle_propose_edits(mcp: &mut McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let Some(base_rev) = args.get("base_revision").and_then(Value::as_u64) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "base_revision は正の整数で指定してください",
        ));
    };
    let expected_digests = match parse_expected_digests(args) {
        Ok(d) => d,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let Some(ops) = args.get("operations").and_then(Value::as_array) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "operations は 1 件以上の配列で指定してください",
        ));
    };
    let summary = args
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("MCP 編集提案")
        .to_owned();
    let rationale = args
        .get("rationale")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();
    let annotation_ids: Vec<AnnotationId> = args
        .get("annotation_ids")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(|s| AnnotationId(s.to_owned()))
                .collect()
        })
        .unwrap_or_default();

    let batch = match translate_operations(mcp.project(), mcp.duration_us(), ops) {
        Ok(b) => b,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let op_count = batch.edits.len();

    match mcp.propose_edits(ProposeEditsRequest {
        base_revision: RevisionNumber(base_rev),
        expected_digests,
        summary,
        rationale,
        annotation_ids,
        operations: batch.edits,
    }) {
        Ok(proposal) => ToolCallOutput::ok_json(json!({
            "proposal_id": proposal.id.0,
            "proposal_version": proposal.version,
            "base_revision": proposal.base_revision.0,
            "status": proposal.status,
            "operation_count": op_count,
            "affected_targets": {
                "subtitles": batch.affected_subtitles.into_iter().collect::<Vec<_>>(),
                "tracks": batch.affected_tracks.into_iter().collect::<Vec<_>>(),
                "clips": batch.affected_clips.into_iter().collect::<Vec<_>>(),
                "nodes": batch.affected_nodes.into_iter().collect::<Vec<_>>(),
                "clip_changed": batch.clip_changed,
                "subtitle_style_changed": batch.style_changed,
                "canvas_changed": batch.canvas_changed,
                "affected_timeline_range_us": batch.affected_range_us,
            },
            "auto_warnings": [],
        })),
        Err(err) => ToolCallOutput::err_json(ToolError::from_proposal_error(err)),
    }
}

fn handle_update_proposal(mcp: &mut McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let Some(proposal_id) = args.get("proposal_id").and_then(Value::as_str) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "update_proposal には proposal_id が必須です",
        ));
    };
    let Some(base_rev) = args.get("base_revision").and_then(Value::as_u64) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "base_revision は正の整数で指定してください",
        ));
    };
    let expected_digests = match parse_expected_digests(args) {
        Ok(d) => d,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let Some(ops) = args.get("operations").and_then(Value::as_array) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "operations は 1 件以上の配列で指定してください",
        ));
    };
    let rationale = args
        .get("rationale")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_owned();

    let batch = match translate_operations(mcp.project(), mcp.duration_us(), ops) {
        Ok(b) => b,
        Err(e) => return ToolCallOutput::err_json(e),
    };
    let op_count = batch.edits.len();

    match mcp.update_proposal(UpdateProposalRequest {
        proposal_id: ProposalId(proposal_id.to_owned()),
        base_revision: RevisionNumber(base_rev),
        expected_digests,
        rationale,
        operations: batch.edits,
    }) {
        Ok(proposal) => ToolCallOutput::ok_json(json!({
            "proposal_id": proposal.id.0,
            "proposal_version": proposal.version,
            "base_revision": proposal.base_revision.0,
            "status": proposal.status,
            "operation_count": op_count,
            "affected_targets": {
                "subtitles": batch.affected_subtitles.into_iter().collect::<Vec<_>>(),
                "tracks": batch.affected_tracks.into_iter().collect::<Vec<_>>(),
                "clips": batch.affected_clips.into_iter().collect::<Vec<_>>(),
                "nodes": batch.affected_nodes.into_iter().collect::<Vec<_>>(),
                "clip_changed": batch.clip_changed,
                "subtitle_style_changed": batch.style_changed,
                "canvas_changed": batch.canvas_changed,
                "affected_timeline_range_us": batch.affected_range_us,
            },
        })),
        Err(err) => ToolCallOutput::err_json(ToolError::from_proposal_error(err)),
    }
}

fn handle_discard_proposal(mcp: &mut McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let Some(proposal_id) = args.get("proposal_id").and_then(Value::as_str) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "discard_proposal には proposal_id が必須です",
        ));
    };
    match mcp.discard_proposal(&ProposalId(proposal_id.to_owned())) {
        Ok(proposal) => ToolCallOutput::ok_json(json!({
            "proposal_id": proposal.id.0,
            "status": proposal.status,
        })),
        Err(err) => ToolCallOutput::err_json(ToolError::from_proposal_error(err)),
    }
}

fn handle_propose_rollback(mcp: &mut McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let Some(base_rev) = args.get("base_revision").and_then(Value::as_u64) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "propose_rollback には base_revision (正の整数) が必須です",
        ));
    };
    let Some(target_id) = args
        .get("target_history_entry_id")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "propose_rollback には target_history_entry_id が必須です",
        ));
    };
    let policy_str = args
        .get("dependency_policy")
        .and_then(Value::as_str)
        .unwrap_or("inspect_only");
    let dependency_policy = match RollbackPolicy::parse(policy_str) {
        Ok(p) => p,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new("VALIDATION_FAILED", err.to_string()));
        }
    };
    let confirm_cascade = args
        .get("confirm_cascade")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    match mcp.propose_rollback(ProposeRollbackRequest {
        base_revision: RevisionNumber(base_rev),
        target_history_entry_id: target_id.to_owned(),
        dependency_policy,
        confirm_cascade,
    }) {
        Ok(outcome) => ToolCallOutput::ok_json(json!({
            "proposal_id": outcome.proposal_id.map(|id| id.0),
            "status": outcome.status,
            "dependency_policy": policy_str,
            "target_history_entry_id": outcome.analysis.target_history_entry_id,
            "target_summary": outcome.analysis.target_summary,
            "impacted_descendants": outcome.analysis.impacted_descendants,
            "independent_descendants": outcome.analysis.independent_descendants,
            "requires_explicit_confirmation": outcome.analysis.requires_explicit_confirmation,
        })),
        Err(err) => ToolCallOutput::err_json(ToolError::from_proposal_error(err)),
    }
}

fn handle_request_export(mcp: &mut McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    if args
        .get("target")
        .and_then(|t| t.get("kind"))
        .and_then(Value::as_str)
        == Some("proposal")
        || args.get("proposal_id").is_some_and(|v| !v.is_null())
    {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "書き出し依頼は確定済みの編集版のみ対象です。未確定の編集提案は指定できません。",
        ));
    }
    let Some(committed_rev) = args.get("committed_revision").and_then(Value::as_u64) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "request_export には committed_revision (正の整数) が必須です",
        ));
    };
    let output_path = args
        .get("output_path")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);
    let preset = args
        .get("preset")
        .and_then(Value::as_str)
        .unwrap_or("standard");
    let aspect_override = match args.get("aspect_ratio").and_then(Value::as_str) {
        None | Some("source") => None,
        Some(raw) => match CanvasAspect::parse(raw) {
            Ok(a) => Some(a),
            Err(err) => {
                return ToolCallOutput::err_json(ToolError::new(
                    "VALIDATION_FAILED",
                    err.to_string(),
                ));
            }
        },
    };
    let burn_subtitles = args
        .get("burn_subtitles")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let approval_mode_str = args
        .get("approval_mode")
        .and_then(Value::as_str)
        .unwrap_or("confirm_before_export");
    let approval_mode = match ExportApprovalMode::parse(approval_mode_str) {
        Ok(mode) => mode,
        Err(msg) => return ToolCallOutput::err_json(ToolError::new("VALIDATION_FAILED", msg)),
    };

    let settings = match ExportSettings::from_v3(
        preset,
        aspect_override,
        burn_subtitles,
        mcp.project().canvas,
    ) {
        Ok(s) => s,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new("VALIDATION_FAILED", err.to_string()));
        }
    };

    match mcp.request_export(RequestExportRequest {
        committed_revision: RevisionNumber(committed_rev),
        output_path,
        settings,
        approval_mode,
    }) {
        Ok(job) => ToolCallOutput::ok_json(json!({
            "export_job_id": job.id.0,
            "locked_revision": job.locked_revision.0,
            "locked_state_digest": job.locked_state_digest.0,
            "approval_mode": job.approval_mode,
            "status": job.status,
            "output_path": job.final_output_path.as_ref().or(job.output_path.as_ref()).map(|p| p.display().to_string()),
            "resolved_settings": job.resolved_settings,
            "error": job.error,
        })),
        Err(err) => ToolCallOutput::err_json(ToolError::from_proposal_error(err)),
    }
}

fn handle_verify_proposal(
    policy: DataDisclosurePolicy,
    mcp: &mut McpProposalService<'_>,
    runtime: Option<&mut SessionRuntime>,
    args: &Value,
) -> ToolCallOutput {
    let Some(proposal_id_str) = args.get("proposal_id").and_then(Value::as_str) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "verify_proposal には proposal_id が必須です",
        ));
    };
    let proposal_id = ProposalId(proposal_id_str.to_owned());
    let staged = match mcp.preview_proposal(&proposal_id) {
        Ok(p) => p,
        Err(err) => return ToolCallOutput::err_json(ToolError::from_proposal_error(err)),
    };
    let committed = mcp.project().clone();
    let duration_us = mcp.duration_us();

    let default_checks = vec![
        json!({ "kind": "subtitle_overlap_and_layout" }),
        json!({ "kind": "ffmpeg_graph_dryrun" }),
    ];
    let checks: &[Value] = args
        .get("checks")
        .and_then(Value::as_array)
        .filter(|arr| !arr.is_empty())
        .map(Vec::as_slice)
        .unwrap_or(&default_checks);

    let mut overall = VerificationStatus::Pass;
    let mut core_results = Vec::new();
    let mut json_results = Vec::new();
    let mut hotspots = BTreeSet::new();

    for check in checks {
        let Some(kind) = check.get("kind").and_then(Value::as_str) else {
            return ToolCallOutput::err_json(ToolError::new(
                "VALIDATION_FAILED",
                "各チェック項目には kind フィールドが必須です",
            ));
        };
        match kind {
            "loudness_target" => {
                if !policy.allow_audio_metrics {
                    return ToolCallOutput::err_json(ToolError::new(
                        "POLICY_DENIED",
                        "データ開示ポリシーにより音声計測が許可されていません。",
                    ));
                }
                let range_us = match parse_range_us(check, "range_us") {
                    Ok(r) => r,
                    Err(e) => return ToolCallOutput::err_json(e),
                };
                let scope = check.get("scope").and_then(Value::as_str).unwrap_or("mix");
                let target_lufs = check.get("target_integrated_lufs").and_then(Value::as_f64);
                let tolerance_lu = check
                    .get("tolerance_lu")
                    .and_then(Value::as_f64)
                    .unwrap_or(1.5);
                let max_true_peak = check.get("max_true_peak_dbtp").and_then(Value::as_f64);
                let clipping_threshold = check
                    .get("clipping_threshold_dbtp")
                    .and_then(Value::as_f64)
                    .unwrap_or(-0.3);

                let loudness_params = LoudnessParams {
                    time_basis: TimeBasis::Timeline,
                    range_us,
                    scope,
                    include_short_term_series: false,
                    series_step_ms: 1000,
                    clipping_threshold_dbtp: clipping_threshold,
                };
                let before = match media::measure_audio_loudness_cached(
                    &committed,
                    duration_us,
                    &loudness_params,
                    runtime.as_deref(),
                ) {
                    Ok(m) => m,
                    Err(err) => return ToolCallOutput::err_json(classify_media_error(err)),
                };
                let after = match media::measure_audio_loudness_cached(
                    &staged,
                    duration_us,
                    &loudness_params,
                    runtime.as_deref(),
                ) {
                    Ok(m) => m,
                    Err(err) => return ToolCallOutput::err_json(classify_media_error(err)),
                };

                let mut reasons = Vec::new();
                if let Some(target) = target_lufs
                    && (after.integrated_lufs - target).abs() > tolerance_lu
                {
                    reasons.push(format!(
                        "integrated_lufs {:.2} が目標 {:.2} ± {:.2} LU の範囲外",
                        after.integrated_lufs, target, tolerance_lu
                    ));
                }
                if let Some(max_tp) = max_true_peak
                    && after.true_peak_dbtp > max_tp
                {
                    reasons.push(format!(
                        "true_peak_dbtp {:.2} が上限 {:.2} dBTP を超過",
                        after.true_peak_dbtp, max_tp
                    ));
                }
                if max_true_peak.is_some() && !after.clipping_spans.is_empty() {
                    reasons.push(format!(
                        "クリッピング区間が {} 件残存",
                        after.clipping_spans.len()
                    ));
                }
                for span in before.clipping_spans.iter().take(2) {
                    hotspots.insert(span.start_us);
                }

                let status = if reasons.is_empty() {
                    VerificationStatus::Pass
                } else {
                    VerificationStatus::Fail
                };
                overall = combine_status(overall, status);

                let delta_lufs = media::round_n(after.integrated_lufs - before.integrated_lufs, 2);
                let delta_tp = media::round_n(after.true_peak_dbtp - before.true_peak_dbtp, 2);
                let detail = if reasons.is_empty() {
                    format!(
                        "BS.1770 計測合格: LUFS {:.2} -> {:.2}, True Peak {:.2} -> {:.2} dBTP, clipping {} -> {}",
                        before.integrated_lufs,
                        after.integrated_lufs,
                        before.true_peak_dbtp,
                        after.true_peak_dbtp,
                        before.clipping_spans.len(),
                        after.clipping_spans.len()
                    )
                } else {
                    reasons.join("; ")
                };

                let mut metrics = BTreeMap::new();
                metrics.insert("before_integrated_lufs".into(), before.integrated_lufs);
                metrics.insert("after_integrated_lufs".into(), after.integrated_lufs);
                metrics.insert("before_true_peak_dbtp".into(), before.true_peak_dbtp);
                metrics.insert("after_true_peak_dbtp".into(), after.true_peak_dbtp);
                metrics.insert(
                    "before_clipping_count".into(),
                    before.clipping_spans.len() as f64,
                );
                metrics.insert(
                    "after_clipping_count".into(),
                    after.clipping_spans.len() as f64,
                );

                core_results.push(VerificationCheckResult {
                    kind: kind.to_owned(),
                    status,
                    detail: detail.clone(),
                    metrics,
                });
                json_results.push(json!({
                    "kind": kind,
                    "standard": LOUDNESS_STANDARD,
                    "scope": scope,
                    "status": status,
                    "before": {
                        "integrated_lufs": before.integrated_lufs,
                        "true_peak_dbtp": before.true_peak_dbtp,
                        "sample_peak_dbfs": before.sample_peak_dbfs,
                        "clipping_count": before.clipping_spans.len(),
                    },
                    "after": {
                        "integrated_lufs": after.integrated_lufs,
                        "true_peak_dbtp": after.true_peak_dbtp,
                        "sample_peak_dbfs": after.sample_peak_dbfs,
                        "clipping_count": after.clipping_spans.len(),
                    },
                    "delta": {
                        "integrated_lufs": delta_lufs,
                        "true_peak_dbtp": delta_tp,
                        "clipping_count": after.clipping_spans.len() as i64 - before.clipping_spans.len() as i64,
                    },
                    "detail": detail,
                }));
            }
            "speech_onset_alignment" => {
                if !policy.allow_audio_metrics {
                    return ToolCallOutput::err_json(ToolError::new(
                        "POLICY_DENIED",
                        "データ開示ポリシーにより音声波形解析が許可されていません。",
                    ));
                }
                let track_id = check
                    .get("track_id")
                    .and_then(Value::as_str)
                    .unwrap_or("mix");
                let subtitle_ids: Vec<String> = check
                    .get("subtitle_ids")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToOwned::to_owned)
                            .collect()
                    })
                    .unwrap_or_else(|| staged.captions.iter().map(|c| c.id.clone()).collect());
                let max_abs_ms = check
                    .get("max_abs_onset_delta_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(80);
                let silence_threshold = check
                    .get("silence_threshold_dbfs")
                    .and_then(Value::as_f64)
                    .unwrap_or(-45.0);
                let min_silence_ms = check
                    .get("min_silence_ms")
                    .and_then(Value::as_i64)
                    .unwrap_or(250);
                let range_us = match parse_range_us(check, "range_us") {
                    Ok(r) => r,
                    Err(e) => return ToolCallOutput::err_json(e),
                };

                let waveform_params = WaveformParams {
                    time_basis: TimeBasis::Timeline,
                    range_us,
                    track_id,
                    requested_bin_ms: 25,
                    silence_threshold_dbfs: silence_threshold,
                    min_silence_ms,
                    compare_subtitle_ids: &subtitle_ids,
                };
                let before = match media::analyze_waveform_and_speech_cached(
                    &committed,
                    duration_us,
                    &waveform_params,
                    runtime.as_deref(),
                    None,
                ) {
                    Ok(a) => a,
                    Err(err) => return ToolCallOutput::err_json(classify_media_error(err)),
                };
                let after = match media::analyze_waveform_and_speech_cached(
                    &staged,
                    duration_us,
                    &waveform_params,
                    runtime.as_deref(),
                    None,
                ) {
                    Ok(a) => a,
                    Err(err) => return ToolCallOutput::err_json(classify_media_error(err)),
                };

                let mut before_map = Map::new();
                let mut after_map = Map::new();
                let mut delta_map = Map::new();
                let mut metrics = BTreeMap::new();
                let mut failures = Vec::new();

                for (b, a) in before
                    .subtitle_alignment
                    .iter()
                    .zip(&after.subtitle_alignment)
                {
                    hotspots.insert(a.subtitle_start_us);
                    let b_ms = b.onset_delta_us.map(|us| us / 1000);
                    let a_ms = a.onset_delta_us.map(|us| us / 1000);
                    let key = format!("{}_onset_delta_ms", a.subtitle_id);
                    before_map.insert(key.clone(), json!(b_ms));
                    after_map.insert(key.clone(), json!(a_ms));
                    if let (Some(bm), Some(am)) = (b_ms, a_ms) {
                        delta_map.insert(key.clone(), json!(am - bm));
                        metrics.insert(format!("before_{key}"), bm as f64);
                        metrics.insert(format!("after_{key}"), am as f64);
                        if am.abs() > max_abs_ms {
                            failures.push(format!(
                                "字幕 {} の開始ズレ {}ms が許容 ±{}ms を超過",
                                a.subtitle_id, am, max_abs_ms
                            ));
                        }
                    } else {
                        failures.push(format!(
                            "字幕 {} に対応する発話立ち上がりが検出できません",
                            a.subtitle_id
                        ));
                    }
                }

                let status = if failures.is_empty() {
                    VerificationStatus::Pass
                } else {
                    VerificationStatus::Fail
                };
                overall = combine_status(overall, status);
                let detail = if failures.is_empty() {
                    format!(
                        "全 {} 件の字幕開始ズレが許容 ±{}ms 以内",
                        subtitle_ids.len(),
                        max_abs_ms
                    )
                } else {
                    failures.join("; ")
                };

                core_results.push(VerificationCheckResult {
                    kind: kind.to_owned(),
                    status,
                    detail: detail.clone(),
                    metrics,
                });
                json_results.push(json!({
                    "kind": kind,
                    "status": status,
                    "before": Value::Object(before_map),
                    "after": Value::Object(after_map),
                    "delta": Value::Object(delta_map),
                    "detail": detail,
                }));
            }
            "subtitle_overlap_and_layout" => {
                let max_lines =
                    check.get("max_lines").and_then(Value::as_u64).unwrap_or(2) as usize;
                let max_chars = check
                    .get("max_chars_per_line")
                    .and_then(Value::as_u64)
                    .unwrap_or(28) as usize;
                let before_issues =
                    check_subtitle_layout(&committed, duration_us, max_lines, max_chars);
                let after_issues =
                    check_subtitle_layout(&staged, duration_us, max_lines, max_chars);
                let status = if after_issues.is_empty() {
                    VerificationStatus::Pass
                } else {
                    VerificationStatus::Warn
                };
                overall = combine_status(overall, status);
                let detail = if after_issues.is_empty() {
                    "字幕の重複・レイアウト異常なし".to_owned()
                } else {
                    after_issues.join("; ")
                };
                let mut metrics = BTreeMap::new();
                metrics.insert("before_issue_count".into(), before_issues.len() as f64);
                metrics.insert("after_issue_count".into(), after_issues.len() as f64);
                core_results.push(VerificationCheckResult {
                    kind: kind.to_owned(),
                    status,
                    detail: detail.clone(),
                    metrics,
                });
                json_results.push(json!({
                    "kind": kind,
                    "status": status,
                    "before": { "issue_count": before_issues.len(), "issues": before_issues },
                    "after": { "issue_count": after_issues.len(), "issues": after_issues },
                    "delta": { "issue_count": after_issues.len() as i64 - before_issues.len() as i64 },
                    "detail": detail,
                }));
            }
            "frame_visual_check" => {
                if !policy.allow_video_frames {
                    return ToolCallOutput::err_json(ToolError::new(
                        "POLICY_DENIED",
                        "データ開示ポリシーにより映像フレーム検証が許可されていません。",
                    ));
                }
                let timestamps: Vec<i64> = check
                    .get("timestamps_us")
                    .and_then(Value::as_array)
                    .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
                    .filter(|v: &Vec<i64>| !v.is_empty())
                    .unwrap_or_else(|| vec![0]);
                let params = FrameInspectParams {
                    time_basis: TimeBasis::Timeline,
                    timestamps_us: &timestamps,
                    width: 320,
                    format: ImageFormat::Jpeg,
                    quality: 75,
                    render_subtitles: true,
                    apply_canvas: true,
                    show_guides: false,
                    contact_sheet: timestamps.len() > 1,
                };
                let after = match media::inspect_video_frames(&staged, duration_us, &params) {
                    Ok(f) => f,
                    Err(err) => return ToolCallOutput::err_json(classify_media_error(err)),
                };
                let black_count = after
                    .frames
                    .iter()
                    .filter(|f| f.visual_stats.is_black_frame)
                    .count();
                let status = if black_count == 0 {
                    VerificationStatus::Pass
                } else {
                    VerificationStatus::Warn
                };
                overall = combine_status(overall, status);
                for &ts in &timestamps {
                    hotspots.insert(ts);
                }
                let detail = format!(
                    "{} フレームを検証（黒画面 {} 件）",
                    after.frames.len(),
                    black_count
                );
                let mut metrics = BTreeMap::new();
                metrics.insert("black_frame_count".into(), black_count as f64);
                core_results.push(VerificationCheckResult {
                    kind: kind.to_owned(),
                    status,
                    detail: detail.clone(),
                    metrics,
                });
                json_results.push(json!({
                    "kind": kind,
                    "status": status,
                    "after": { "frame_count": after.frames.len(), "black_frame_count": black_count },
                    "detail": detail,
                }));
            }
            "ffmpeg_graph_dryrun" => {
                let range_us = match parse_range_us(check, "range_us") {
                    Ok(r) => r,
                    Err(e) => return ToolCallOutput::err_json(e),
                };
                match media::ffmpeg_graph_dryrun(&staged, duration_us, range_us) {
                    Ok(detail) => {
                        core_results.push(VerificationCheckResult {
                            kind: kind.to_owned(),
                            status: VerificationStatus::Pass,
                            detail: detail.clone(),
                            metrics: BTreeMap::new(),
                        });
                        json_results.push(json!({
                            "kind": kind,
                            "status": VerificationStatus::Pass,
                            "detail": detail,
                        }));
                    }
                    Err(err) => {
                        overall = VerificationStatus::Fail;
                        let detail = err.to_string();
                        core_results.push(VerificationCheckResult {
                            kind: kind.to_owned(),
                            status: VerificationStatus::Fail,
                            detail: detail.clone(),
                            metrics: BTreeMap::new(),
                        });
                        json_results.push(json!({
                            "kind": kind,
                            "status": VerificationStatus::Fail,
                            "detail": detail,
                        }));
                    }
                }
            }
            other => {
                return ToolCallOutput::err_json(ToolError::new(
                    "VALIDATION_FAILED",
                    format!("未対応の検証チェック種別です: {other}"),
                ));
            }
        }
    }

    let review_hotspots_us: Vec<i64> = hotspots.into_iter().collect();
    match mcp.record_verification(
        &proposal_id,
        overall,
        core_results,
        review_hotspots_us.clone(),
    ) {
        Ok(evidence) => ToolCallOutput::ok_json(json!({
            "evidence_id": evidence.id.0,
            "proposal_id": evidence.proposal_id.0,
            "proposal_version": evidence.proposal_version,
            "base_revision": evidence.base_revision.0,
            "overall_status": evidence.overall_status,
            "results": json_results,
            "review_hotspots_us": review_hotspots_us,
        })),
        Err(err) => ToolCallOutput::err_json(ToolError::from_proposal_error(err)),
    }
}

fn handle_compare_proposal_frames(
    policy: DataDisclosurePolicy,
    mcp: &McpProposalService<'_>,
    args: &Value,
) -> ToolCallOutput {
    if !policy.allow_video_frames {
        return ToolCallOutput::err_json(ToolError::new(
            "POLICY_DENIED",
            "プロジェクトのデータ開示ポリシーにより映像フレーム画像の外部開示が許可されていません。",
        ));
    }
    let Some(proposal_id_str) = args.get("proposal_id").and_then(Value::as_str) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "compare_proposal_frames には proposal_id が必須です",
        ));
    };
    let Some(ts_arr) = args.get("timestamps_us").and_then(Value::as_array) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "timestamps_us は 1〜4 点の整数マイクロ秒配列で指定してください",
        ));
    };
    let mut timestamps_us = Vec::with_capacity(ts_arr.len());
    for v in ts_arr {
        let Some(ts) = v.as_i64() else {
            return ToolCallOutput::err_json(ToolError::new(
                "VALIDATION_FAILED",
                "timestamps_us の各要素は整数マイクロ秒で指定してください",
            ));
        };
        timestamps_us.push(ts);
    }
    let width = args
        .get("width")
        .and_then(Value::as_u64)
        .map_or(640, |w| w as u32);
    let format_raw = args.get("format").and_then(Value::as_str).unwrap_or("jpeg");
    let format = match ImageFormat::parse(format_raw) {
        Ok(f) => f,
        Err(err) => {
            return ToolCallOutput::err_json(ToolError::new("VALIDATION_FAILED", err.to_string()));
        }
    };
    let quality = args
        .get("quality")
        .and_then(Value::as_u64)
        .map_or(78, |q| q.clamp(1, 100) as u8);
    let render_subtitles = args
        .get("render_subtitles")
        .and_then(Value::as_bool)
        .unwrap_or(true);
    let apply_canvas = args
        .get("apply_canvas")
        .and_then(Value::as_bool)
        .unwrap_or(true);

    let proposal_id = ProposalId(proposal_id_str.to_owned());
    let staged = match mcp.preview_proposal(&proposal_id) {
        Ok(p) => p,
        Err(err) => return ToolCallOutput::err_json(ToolError::from_proposal_error(err)),
    };
    let compare_params = CompareFramesParams {
        timestamps_us: &timestamps_us,
        width,
        format,
        quality,
        render_subtitles,
        apply_canvas,
    };
    match media::compare_proposal_frames(mcp.project(), &staged, mcp.duration_us(), &compare_params)
    {
        Ok(output) => ToolCallOutput::ok_image_and_json(
            &output.image_bytes,
            output.mime_type,
            json!({
                "proposal_id": proposal_id.0,
                "base_revision": mcp.current_revision().number.0,
                "layout": "before_after_side_by_side",
                "image_dimensions": {
                    "width": output.width,
                    "height": output.height,
                    "format": output.format,
                    "bytes": output.image_bytes.len(),
                },
                "comparisons": output.comparisons,
            }),
        ),
        Err(err) => ToolCallOutput::err_json(classify_media_error(err)),
    }
}

fn handle_submit_proposal_for_review(
    mcp: &mut McpProposalService<'_>,
    args: &Value,
) -> ToolCallOutput {
    let Some(proposal_id) = args.get("proposal_id").and_then(Value::as_str) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "submit_proposal_for_review には proposal_id が必須です",
        ));
    };
    let Some(evidence_id) = args.get("evidence_id").and_then(Value::as_str) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "submit_proposal_for_review には evidence_id が必須です",
        ));
    };
    let review_note = args
        .get("review_note")
        .and_then(Value::as_str)
        .unwrap_or("");
    let focus_timestamps_us: Vec<i64> = args
        .get("focus_timestamps_us")
        .and_then(Value::as_array)
        .map(|arr| arr.iter().filter_map(Value::as_i64).collect())
        .unwrap_or_default();

    match mcp.submit_proposal_for_review(
        &ProposalId(proposal_id.to_owned()),
        &EvidenceId(evidence_id.to_owned()),
        review_note,
        focus_timestamps_us,
    ) {
        Ok(proposal) => ToolCallOutput::ok_json(json!({
            "proposal_id": proposal.id.0,
            "evidence_id": evidence_id,
            "status": proposal.status,
            "ui_notified": false,
            "submitted_at": utc_now_rfc3339(),
        })),
        Err(err) => ToolCallOutput::err_json(ToolError::from_proposal_error(err)),
    }
}

fn handle_get_review_status(mcp: &McpProposalService<'_>, args: &Value) -> ToolCallOutput {
    let Some(proposal_id) = args.get("proposal_id").and_then(Value::as_str) else {
        return ToolCallOutput::err_json(ToolError::new(
            "VALIDATION_FAILED",
            "get_review_status には proposal_id が必須です",
        ));
    };
    match mcp.get_review_status(&ProposalId(proposal_id.to_owned())) {
        Ok(proposal) => ToolCallOutput::ok_json(json!({
            "proposal_id": proposal.id.0,
            "proposal_version": proposal.version,
            "base_revision": proposal.base_revision.0,
            "status": proposal.status,
            "committed_revision": proposal.committed_revision.map(|r| r.0),
            "evidence_id": proposal.evidence.as_ref().map(|e| e.id.0.clone()),
            "overall_verification_status": proposal.evidence.as_ref().map(|e| e.overall_status),
            "review_note": proposal.review_note,
            "focus_timestamps_us": proposal.focus_timestamps_us,
            "human_feedback": {
                "reject_reason": proposal.reject_reason,
                "annotation_ids": proposal.annotation_ids.iter().map(|id| id.0.clone()).collect::<Vec<_>>(),
            },
        })),
        Err(err) => ToolCallOutput::err_json(ToolError::from_proposal_error(err)),
    }
}

fn combine_status(a: VerificationStatus, b: VerificationStatus) -> VerificationStatus {
    match (a, b) {
        (VerificationStatus::Fail, _) | (_, VerificationStatus::Fail) => VerificationStatus::Fail,
        (VerificationStatus::Warn, _) | (_, VerificationStatus::Warn) => VerificationStatus::Warn,
        _ => VerificationStatus::Pass,
    }
}

fn check_subtitle_layout(
    project: &Project,
    duration_us: i64,
    max_lines: usize,
    max_chars_per_line: usize,
) -> Vec<String> {
    let mut issues = Vec::new();
    let clip = project.playback_range(duration_us);
    let mut intervals: Vec<(i64, i64, &str)> = project
        .captions
        .iter()
        .map(|c| {
            let (s, e, _, _) = media::caption_times(project, clip, c);
            (s, e, c.id.as_str())
        })
        .collect();
    intervals.sort_by_key(|&(s, e, _)| (s, e));

    for pair in intervals.windows(2) {
        if pair[0].1 > pair[1].0 {
            issues.push(format!(
                "字幕 {} と {} の表示区間が重複しています",
                pair[0].2, pair[1].2
            ));
        }
    }
    for caption in &project.captions {
        let lines: Vec<&str> = caption.text.lines().collect();
        if lines.len() > max_lines {
            issues.push(format!(
                "字幕 {} の行数が {} 行で上限 {} 行を超えています",
                caption.id,
                lines.len(),
                max_lines
            ));
        }
        if let Some(longest) = lines.iter().map(|l| l.chars().count()).max()
            && longest > max_chars_per_line
        {
            issues.push(format!(
                "字幕 {} の 1 行文字数が {} 文字で上限 {} 文字を超えています",
                caption.id, longest, max_chars_per_line
            ));
        }
    }
    issues
}

fn classify_media_error(err: anyhow::Error) -> ToolError {
    let msg = err.to_string();
    let code = if msg.contains("範囲") && msg.contains("外") {
        "OUT_OF_BOUNDS"
    } else if msg.contains("見つかりません")
        && (msg.contains("動画") || msg.contains("音声ファイル"))
    {
        "MEDIA_UNAVAILABLE"
    } else if msg.contains("見つかりません") {
        "VALIDATION_FAILED"
    } else {
        "MEDIA_UNAVAILABLE"
    };
    ToolError::new(code, msg)
}

fn utc_now_rfc3339() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs()) as i64;
    let days = secs.div_euclid(86_400);
    let sod = secs.rem_euclid(86_400);
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;
    let (year, month, day) = civil_from_days(days);
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
}

/// Howard Hinnant's civil-from-days algorithm converting days since 1970-01-01 to (Y, M, D).
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = if m <= 2 { y + 1 } else { y };
    (year, m as u32, d as u32)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tool_definitions_match_authoritative_exposed_list_and_exclude_accept() {
        let defs = tool_definitions();
        let names: Vec<&str> = defs
            .iter()
            .map(|def| def["name"].as_str().expect("tool has name"))
            .collect();
        assert_eq!(names.as_slice(), McpProposalService::exposed_tools());
        assert!(!names.iter().any(|name| name.contains("accept")));
        assert!(!names.iter().any(|name| name.contains("reject")));
    }

    #[test]
    fn civil_date_matches_known_epoch_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(20_789), (2026, 12, 2));
    }

    #[test]
    fn propose_rollback_supports_inspect_preserve_independent_and_cascade_policies() {
        use meditor_core::{
            human_review::HumanReviewController,
            project::{Caption, SECOND, Track},
            proposal::EditingSession,
        };

        let mut project = Project::new(
            "vid.mp4".into(),
            vec![Track {
                path: "v.wav".into(),
                name: "voice".into(),
                offset_us: 0,
                gain: 1.0,
            }],
        )
        .unwrap();
        project.captions.push(Caption {
            id: "sub_01".into(),
            start_us: 0,
            end_us: 1_000_000,
            speaker: "話者A".into(),
            text: "初期".into(),
        });
        let mut session = EditingSession::new(project, 10 * SECOND);
        let probe = VideoProbeInfo {
            width: 640,
            height: 360,
            fps: 30.0,
            duration_us: 10 * SECOND,
            is_vfr: false,
            has_edit_list: false,
            has_audio_stream: false,
        };
        let policy = DataDisclosurePolicy::default();

        // Commit chg_001: set track gain to -6 dB
        let chg1 = {
            let mut mcp = McpProposalService::new(&mut session);
            let dig = mcp.current_revision().state_digest.0.clone();
            let out = dispatch_tool(
                "proj",
                &probe,
                policy,
                &mut mcp,
                "propose_edits",
                &json!({
                    "base_revision": 1,
                    "expected_digests": { "timeline": dig },
                    "summary": "音量変更",
                    "operations": [{ "op": "audio.set_track_gain", "track_id": "voice", "gain_db": -6.0 }]
                }),
            );
            assert!(!out.is_error);
            let v: Value = serde_json::from_str(out.content[0]["text"].as_str().unwrap()).unwrap();
            let pid = ProposalId(v["proposal_id"].as_str().unwrap().to_owned());
            let ev = mcp
                .record_verification(&pid, VerificationStatus::Pass, Vec::new(), Vec::new())
                .unwrap()
                .id
                .clone();
            mcp.submit_proposal_for_review(&pid, &ev, "ok", Vec::new())
                .unwrap();
            pid
        };
        let acc1 = HumanReviewController::new(&mut session)
            .accept_proposal(&chg1)
            .unwrap();
        let chg1_id = acc1.history_entry_id.unwrap();

        // Commit chg_002 (independent): edit subtitle
        let chg2 = {
            let mut mcp = McpProposalService::new(&mut session);
            let dig = mcp.current_revision().state_digest.0.clone();
            let out = dispatch_tool(
                "proj",
                &probe,
                policy,
                &mut mcp,
                "propose_edits",
                &json!({
                    "base_revision": 2,
                    "expected_digests": { "timeline": dig },
                    "summary": "字幕修正",
                    "operations": [{ "op": "subtitle.update", "subtitle_id": "sub_01", "text": "確定字幕" }]
                }),
            );
            assert!(!out.is_error);
            let v: Value = serde_json::from_str(out.content[0]["text"].as_str().unwrap()).unwrap();
            let pid = ProposalId(v["proposal_id"].as_str().unwrap().to_owned());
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
            .accept_proposal(&chg2)
            .unwrap();

        // 1. inspect_only produces no proposal
        let rb_pid = {
            let mut mcp = McpProposalService::new(&mut session);
            let inspect = dispatch_tool(
                "proj",
                &probe,
                policy,
                &mut mcp,
                "propose_rollback",
                &json!({
                    "base_revision": 3,
                    "target_history_entry_id": chg1_id,
                    "dependency_policy": "inspect_only"
                }),
            );
            assert!(!inspect.is_error);
            let iv: Value =
                serde_json::from_str(inspect.content[0]["text"].as_str().unwrap()).unwrap();
            assert!(iv["proposal_id"].is_null());
            assert_eq!(iv["requires_explicit_confirmation"], false);
            assert_eq!(iv["independent_descendants"], json!(["chg_002"]));

            // 2. preserve_independent creates a normal draft proposal (NOT applied yet)
            let preserve = dispatch_tool(
                "proj",
                &probe,
                policy,
                &mut mcp,
                "propose_rollback",
                &json!({
                    "base_revision": 3,
                    "target_history_entry_id": chg1_id,
                    "dependency_policy": "preserve_independent"
                }),
            );
            assert!(!preserve.is_error);
            let pv: Value =
                serde_json::from_str(preserve.content[0]["text"].as_str().unwrap()).unwrap();
            let pid = ProposalId(pv["proposal_id"].as_str().unwrap().to_owned());
            assert_eq!(pv["status"], "draft");
            // Committed state untouched before accept
            assert!((mcp.project().audio[0].gain - 1.0).abs() > 0.1);
            let ev = mcp
                .record_verification(&pid, VerificationStatus::Pass, Vec::new(), Vec::new())
                .unwrap()
                .id
                .clone();
            mcp.submit_proposal_for_review(&pid, &ev, "rollback", Vec::new())
                .unwrap();
            pid
        };

        let acc_rb = HumanReviewController::new(&mut session)
            .accept_proposal(&rb_pid)
            .unwrap();
        let rb_entry_id = acc_rb.history_entry_id.unwrap();
        let rb_entry = session.history().entry(&rb_entry_id).unwrap();
        assert_eq!(rb_entry.rollback_of.as_deref(), Some(chg1_id.as_str()));
        // Gain restored to 1.0 while independent subtitle edit is preserved!
        assert!((session.project().audio[0].gain - 1.0).abs() < 1e-6);
        assert_eq!(session.project().captions[0].text, "確定字幕");

        // 3. cascade_with_confirmation detects dependency on chg_002 if another edit touches sub_01
        let chg4 = {
            let mut mcp = McpProposalService::new(&mut session);
            let dig = mcp.current_revision().state_digest.0.clone();
            let out = dispatch_tool(
                "proj",
                &probe,
                policy,
                &mut mcp,
                "propose_edits",
                &json!({
                    "base_revision": 4,
                    "expected_digests": { "timeline": dig },
                    "summary": "字幕さらに修正",
                    "operations": [{ "op": "subtitle.update", "subtitle_id": "sub_01", "text": "最終字幕" }]
                }),
            );
            let v: Value = serde_json::from_str(out.content[0]["text"].as_str().unwrap()).unwrap();
            let pid = ProposalId(v["proposal_id"].as_str().unwrap().to_owned());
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
            .accept_proposal(&chg4)
            .unwrap();

        let mut mcp = McpProposalService::new(&mut session);
        let unconfirmed = dispatch_tool(
            "proj",
            &probe,
            policy,
            &mut mcp,
            "propose_rollback",
            &json!({
                "base_revision": 5,
                "target_history_entry_id": "chg_002",
                "dependency_policy": "cascade_with_confirmation"
            }),
        );
        assert!(!unconfirmed.is_error);
        let uv: Value =
            serde_json::from_str(unconfirmed.content[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(uv["status"], "confirmation_required");
        assert_eq!(uv["requires_explicit_confirmation"], true);
        assert!(uv["proposal_id"].is_null());
        assert_eq!(uv["impacted_descendants"].as_array().unwrap().len(), 1);

        let confirmed = dispatch_tool(
            "proj",
            &probe,
            policy,
            &mut mcp,
            "propose_rollback",
            &json!({
                "base_revision": 5,
                "target_history_entry_id": "chg_002",
                "dependency_policy": "cascade_with_confirmation",
                "confirm_cascade": true
            }),
        );
        assert!(!confirmed.is_error);
        let cv: Value =
            serde_json::from_str(confirmed.content[0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(cv["status"], "draft");
        assert!(cv["proposal_id"].as_str().is_some());
    }

    #[test]
    fn run_local_media_job_schema_exposes_diarize_and_its_arguments() {
        let defs = tool_definitions();
        let tool = defs
            .iter()
            .find(|t| t["name"] == "run_local_media_job")
            .expect("run_local_media_job tool definition");
        let props = &tool["inputSchema"]["properties"];
        let job_kinds: Vec<&str> = props["job_kind"]["enum"]
            .as_array()
            .unwrap()
            .iter()
            .map(|v| v.as_str().unwrap())
            .collect();
        assert!(
            job_kinds.contains(&"diarize"),
            "job_kind enum: {job_kinds:?}"
        );
        for required_prop in [
            "diarize_engine_path",
            "segmentation_model_path",
            "embedding_model_path",
            "num_speakers",
            "cluster_threshold",
            "speaker_names",
            "separation_engine_path",
            "vocals_model_path",
            "accompaniment_model_path",
            "output_dir",
        ] {
            assert!(
                props.get(required_prop).is_some(),
                "missing schema property {required_prop}"
            );
        }
        let desc = tool["description"].as_str().unwrap();
        assert!(desc.contains("UNSUPPORTED"), "description: {desc}");
    }
}
