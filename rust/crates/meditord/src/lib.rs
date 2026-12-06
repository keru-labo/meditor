//! Local editing core daemon for meditor (DESIGN.md §1.3).
//!
//! `mcp.*` RPCs route through [`meditor_core::proposal::McpProposalService`] and never expose
//! proposal acceptance. `human.*` RPCs are reserved for the Phase 2 check UI.

#![forbid(unsafe_code)]

pub mod cache;
pub(crate) mod jobs;
pub mod media;
pub mod notifications;
pub(crate) mod ops;
pub mod rpc;
pub mod tools;

use crate::notifications::{
    ANNOTATION_REQUEST_NOTIFICATION_METHOD, NotificationHub, SUBSCRIBE_ANNOTATION_REQUESTS_RPC,
    build_annotation_added_notification, build_proposal_rejected_notification,
};

#[cfg(not(any(unix, windows)))]
use crate::rpc::UNSUPPORTED_TRANSPORT_ERROR;
#[cfg(any(unix, windows))]
use crate::rpc::{RpcListener, RpcStream};
use crate::{
    cache::SessionRuntime,
    media::{VideoProbeInfo, probe_video_info},
    rpc::{
        INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, JSONRPC_VERSION, METHOD_NOT_FOUND,
        PARSE_ERROR, RpcRequest, RpcResponse,
    },
    tools::{ToolCallOutput, ToolError},
};
#[cfg(not(any(unix, windows)))]
use anyhow::bail;
use anyhow::{Result, ensure};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use meditor_core::{
    history::Edit,
    human_review::HumanReviewController,
    project::{ClipRange, Project},
    proposal::{
        AnnotationStatus, AnnotationTarget, DataDisclosurePolicy, EditingSession, ExportJob,
        ExportJobId, McpProposalService, Proposal, ProposalId, linear_gain_to_db,
    },
};
use serde_json::{Value, json};
#[cfg(any(unix, windows))]
use std::thread;
use std::{
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

pub struct LoadedDaemonSession {
    pub project_id: String,
    pub project_path: PathBuf,
    pub video_info: VideoProbeInfo,
    pub policy: DataDisclosurePolicy,
    pub session: EditingSession,
    pub runtime: SessionRuntime,
}

impl LoadedDaemonSession {
    pub fn open(
        project_path: &Path,
        project_id_override: Option<String>,
        policy: DataDisclosurePolicy,
    ) -> Result<Self> {
        let project_path = std::path::absolute(project_path)?;
        let mut project = Project::load(&project_path)?;
        let video_info = probe_video_info(&project.video)?;
        let history = project.take_edit_history(video_info.duration_us)?;
        let session = EditingSession::with_history(project, video_info.duration_us, history);
        let project_id = project_id_override
            .filter(|id| !id.trim().is_empty())
            .unwrap_or_else(|| derive_project_id(&project_path));
        let runtime = SessionRuntime::for_project_path(&project_path);
        Ok(Self {
            project_id,
            project_path,
            video_info,
            policy,
            session,
            runtime,
        })
    }

    pub fn handle_mcp_tool_call(&mut self, name: &str, args: &Value) -> ToolCallOutput {
        let mut mcp = McpProposalService::new(&mut self.session);
        tools::dispatch_tool_with_runtime(
            &self.project_id,
            &self.video_info,
            self.policy,
            &mut mcp,
            Some(&mut self.runtime),
            name,
            args,
        )
    }
}

pub fn derive_project_id(path: &Path) -> String {
    let raw = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("project");
    let sanitized: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "project".to_owned()
    } else {
        sanitized
    }
}

pub struct DaemonHandle {
    pub socket_path: PathBuf,
    #[cfg(any(unix, windows))]
    shared: Arc<Mutex<LoadedDaemonSession>>,
    #[cfg(any(unix, windows))]
    shutdown: Arc<AtomicBool>,
    #[cfg(any(unix, windows))]
    hub: Arc<NotificationHub>,
    #[cfg(any(unix, windows))]
    join: Option<thread::JoinHandle<()>>,
}

impl DaemonHandle {
    #[cfg(any(unix, windows))]
    pub fn shared_session(&self) -> &Arc<Mutex<LoadedDaemonSession>> {
        &self.shared
    }

    pub fn stop(&mut self) {
        #[cfg(any(unix, windows))]
        {
            self.shutdown.store(true, Ordering::SeqCst);
            self.hub.close_all();
            RpcListener::wake(&self.socket_path);
            if let Some(handle) = self.join.take() {
                let _ = handle.join();
            }
            RpcListener::cleanup(&self.socket_path);
        }
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

#[cfg(any(unix, windows))]
pub fn spawn_daemon(state: LoadedDaemonSession, socket_path: PathBuf) -> Result<DaemonHandle> {
    let listener = RpcListener::bind(&socket_path)?;
    let shared = Arc::new(Mutex::new(state));
    let hub = Arc::new(NotificationHub::new());
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_loop = Arc::clone(&shutdown);
    let hub_loop = Arc::clone(&hub);
    let socket_cleanup = socket_path.clone();

    let shared_loop = Arc::clone(&shared);
    let join = thread::spawn(move || {
        serve_listener(
            listener,
            shared_loop,
            hub_loop,
            shutdown_loop,
            &socket_cleanup,
        );
    });

    Ok(DaemonHandle {
        socket_path,
        shared,
        shutdown,
        hub,
        join: Some(join),
    })
}

#[cfg(not(any(unix, windows)))]
pub fn spawn_daemon(_state: LoadedDaemonSession, _socket_path: PathBuf) -> Result<DaemonHandle> {
    bail!(UNSUPPORTED_TRANSPORT_ERROR)
}

#[cfg(any(unix, windows))]
pub fn run_daemon_blocking(state: LoadedDaemonSession, socket_path: &Path) -> Result<()> {
    let listener = RpcListener::bind(socket_path)?;
    let shared = Arc::new(Mutex::new(state));
    let hub = Arc::new(NotificationHub::new());
    let shutdown = Arc::new(AtomicBool::new(false));
    serve_listener(listener, shared, hub, shutdown, socket_path);
    RpcListener::cleanup(socket_path);
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub fn run_daemon_blocking(_state: LoadedDaemonSession, _socket_path: &Path) -> Result<()> {
    bail!(UNSUPPORTED_TRANSPORT_ERROR)
}

#[cfg(any(unix, windows))]
fn serve_listener(
    listener: RpcListener,
    shared: Arc<Mutex<LoadedDaemonSession>>,
    hub: Arc<NotificationHub>,
    shutdown: Arc<AtomicBool>,
    socket_path: &Path,
) {
    loop {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = listener.accept() else {
            if shutdown.load(Ordering::SeqCst) {
                break;
            }
            continue;
        };
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let state = Arc::clone(&shared);
        let hub_conn = Arc::clone(&hub);
        let flag = Arc::clone(&shutdown);
        let sock = socket_path.to_path_buf();
        thread::spawn(move || {
            let _ = handle_connection(stream, state, hub_conn, flag, &sock);
        });
    }
    hub.close_all();
}

#[cfg(any(unix, windows))]
fn handle_connection(
    stream: RpcStream,
    shared: Arc<Mutex<LoadedDaemonSession>>,
    hub: Arc<NotificationHub>,
    shutdown: Arc<AtomicBool>,
    socket_path: &Path,
) -> Result<()> {
    let (mut reader, mut writer) = stream.into_split();
    while let Some(line) = reader.read_line()? {
        if line.trim().is_empty() {
            continue;
        }
        match handle_rpc_line(&line, &shared, &hub, &shutdown) {
            RpcAction::None => {}
            RpcAction::Respond(resp) => {
                let encoded = serde_json::to_string(&resp)?;
                writer.write_line(&encoded)?;
            }
            RpcAction::Subscribe {
                response,
                sub_id,
                rx,
            } => {
                let encoded = serde_json::to_string(&response)?;
                if let Err(err) = writer.write_line(&encoded) {
                    hub.unsubscribe(sub_id);
                    return Err(err);
                }
                // Connection transitions to push-only mode after acknowledging subscription.
                drop(reader);
                while let Ok(notification_line) = rx.recv() {
                    if shutdown.load(Ordering::SeqCst) {
                        break;
                    }
                    if writer.write_line(&notification_line).is_err() {
                        break;
                    }
                }
                hub.unsubscribe(sub_id);
                return Ok(());
            }
        }
        if shutdown.load(Ordering::SeqCst) {
            hub.close_all();
            RpcListener::wake(socket_path);
            break;
        }
    }
    Ok(())
}

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
enum RpcAction {
    None,
    Respond(RpcResponse),
    Subscribe {
        response: RpcResponse,
        sub_id: u64,
        rx: std::sync::mpsc::Receiver<String>,
    },
}

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn handle_rpc_line(
    line: &str,
    shared: &Arc<Mutex<LoadedDaemonSession>>,
    hub: &Arc<NotificationHub>,
    shutdown: &Arc<AtomicBool>,
) -> RpcAction {
    match serde_json::from_str::<RpcRequest>(line) {
        Ok(req) => dispatch_rpc(req, shared, hub, shutdown),
        Err(err) => RpcAction::Respond(RpcResponse::err(
            Value::Null,
            PARSE_ERROR,
            format!("JSON 解析エラー: {err}"),
            None,
        )),
    }
}

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn dispatch_rpc(
    req: RpcRequest,
    shared: &Arc<Mutex<LoadedDaemonSession>>,
    hub: &Arc<NotificationHub>,
    shutdown: &Arc<AtomicBool>,
) -> RpcAction {
    let Some(id) = req.id else {
        return RpcAction::None;
    };
    if req.jsonrpc != JSONRPC_VERSION {
        return RpcAction::Respond(RpcResponse::err(
            id,
            INVALID_REQUEST,
            "jsonrpc は \"2.0\" である必要があります",
            None,
        ));
    }
    let params = req.params.unwrap_or_else(|| json!({}));

    if req.method == SUBSCRIBE_ANNOTATION_REQUESTS_RPC {
        let (project_id, revision) = {
            let guard = shared.lock().expect("daemon state lock");
            (guard.project_id.clone(), guard.session.revision().number.0)
        };
        let Some((sub_id, rx)) = hub.subscribe() else {
            return RpcAction::Respond(RpcResponse::err(
                id,
                INTERNAL_ERROR,
                "meditord は終了処理中のため購読を開始できません",
                None,
            ));
        };
        return RpcAction::Subscribe {
            response: RpcResponse::ok(
                id,
                json!({
                    "subscribed": true,
                    "subscription_id": sub_id,
                    "method": ANNOTATION_REQUEST_NOTIFICATION_METHOD,
                    "project_id": project_id,
                    "revision": revision,
                }),
            ),
            sub_id,
            rx,
        };
    }

    let response = match req.method.as_str() {
        "daemon.ping" => {
            let guard = shared.lock().expect("daemon state lock");
            RpcResponse::ok(
                id,
                json!({
                    "ok": true,
                    "pid": std::process::id(),
                    "project_id": guard.project_id,
                    "revision": guard.session.revision().number.0,
                    "annotation_subscribers": hub.subscriber_count(),
                }),
            )
        }
        "daemon.shutdown" => {
            shutdown.store(true, Ordering::SeqCst);
            RpcResponse::ok(id, json!({ "ok": true }))
        }
        "daemon.policy.get" => {
            let guard = shared.lock().expect("daemon state lock");
            RpcResponse::ok(
                id,
                serde_json::to_value(guard.policy).expect("policy serializes"),
            )
        }
        "daemon.policy.set" => {
            let mut guard = shared.lock().expect("daemon state lock");
            if let Some(v) = params.get("allow_video_frames").and_then(Value::as_bool) {
                guard.policy.allow_video_frames = v;
            }
            if let Some(v) = params.get("allow_audio_metrics").and_then(Value::as_bool) {
                guard.policy.allow_audio_metrics = v;
            }
            if let Some(v) = params.get("allow_transcription").and_then(Value::as_bool) {
                guard.policy.allow_transcription = v;
            }
            RpcResponse::ok(
                id,
                serde_json::to_value(guard.policy).expect("policy serializes"),
            )
        }
        "mcp.tools.list" => RpcResponse::ok(id, json!({ "tools": tools::tool_definitions() })),
        "mcp.tools.call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return RpcAction::Respond(RpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "mcp.tools.call には name が必須です",
                    None,
                ));
            };
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mut guard = shared.lock().expect("daemon state lock");
            let output = guard.handle_mcp_tool_call(name, &arguments);
            RpcResponse::ok(
                id,
                serde_json::to_value(output).expect("tool output serializes"),
            )
        }
        // Human-only review RPCs for the Phase 2 check UI; never exposed on MCP.
        "ui.render_audio_window" => {
            let (Some(start_us), Some(end_us)) = (
                params.get("start_us").and_then(Value::as_i64),
                params.get("end_us").and_then(Value::as_i64),
            ) else {
                return RpcAction::Respond(RpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "start_us と end_us が必須です",
                    None,
                ));
            };
            let (project, duration_us) = {
                let guard = shared.lock().expect("daemon state lock");
                (guard.session.project().clone(), guard.session.duration_us())
            };
            let timeline_us = project.timeline_duration_us(duration_us);
            let end_us = end_us.min(timeline_us);
            if start_us < 0 || start_us >= end_us {
                return RpcAction::Respond(RpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "再生区間が空かタイムライン範囲外です",
                    None,
                ));
            }
            match media::render_playback_pcm(&project, duration_us, [start_us, end_us]) {
                Ok(pcm) => RpcResponse::ok(
                    id,
                    json!({
                        "start_us": start_us,
                        "end_us": end_us,
                        "sample_rate": media::PLAYBACK_SAMPLE_RATE,
                        "channels": media::PLAYBACK_CHANNELS,
                        "pcm_s16le_base64": BASE64.encode(pcm),
                    }),
                ),
                Err(err) => RpcResponse::err(id, INTERNAL_ERROR, err.to_string(), None),
            }
        }
        "human.list_proposals" => {
            let only_open = params
                .get("only_open")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let guard = shared.lock().expect("daemon state lock");
            let clip = guard
                .session
                .project()
                .playback_range(guard.session.duration_us());
            let open_annotation_count = guard
                .session
                .annotations()
                .iter()
                .filter(|ann| ann.status == AnnotationStatus::Open)
                .count();
            let proposals: Vec<Value> = guard
                .session
                .proposals()
                .iter()
                .filter(|proposal| !only_open || proposal.status.is_open())
                .map(|proposal| serialize_proposal_for_ui(proposal, guard.session.project(), clip))
                .collect();
            RpcResponse::ok(
                id,
                json!({
                    "revision": guard.session.revision().number.0,
                    "open_annotation_count": open_annotation_count,
                    "proposals": proposals,
                }),
            )
        }
        "human.accept_proposal" => {
            let Some(pid) = params.get("proposal_id").and_then(Value::as_str) else {
                return RpcAction::Respond(RpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "proposal_id が必須です",
                    None,
                ));
            };
            let mut guard = shared.lock().expect("daemon state lock");
            let res = HumanReviewController::new(&mut guard.session)
                .accept_proposal(&ProposalId(pid.to_owned()));
            match res {
                Ok(outcome) => RpcResponse::ok(
                    id,
                    json!({
                        "proposal_id": outcome.proposal_id.0,
                        "committed_revision": outcome.committed_revision.number.0,
                        "state_digest": outcome.committed_revision.state_digest.0,
                        "resolved_annotations": outcome.resolved_annotations.iter().map(|a| a.0.clone()).collect::<Vec<_>>(),
                        "history_entry_id": outcome.history_entry_id,
                    }),
                ),
                Err(err) => {
                    let tool_err = ToolError::from_proposal_error(err);
                    RpcResponse::err(
                        id,
                        INTERNAL_ERROR,
                        tool_err.message,
                        Some(json!({ "code": tool_err.code, "details": tool_err.details })),
                    )
                }
            }
        }
        "human.reject_proposal" => {
            let Some(pid) = params.get("proposal_id").and_then(Value::as_str) else {
                return RpcAction::Respond(RpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "proposal_id が必須です",
                    None,
                ));
            };
            let reason = params.get("reason").and_then(Value::as_str).unwrap_or("");
            let (response, notification) = {
                let mut guard = shared.lock().expect("daemon state lock");
                let project_id = guard.project_id.clone();
                let current_revision = guard.session.revision().number.0;
                match HumanReviewController::new(&mut guard.session)
                    .reject_proposal(&ProposalId(pid.to_owned()), reason)
                {
                    Ok(prop) => {
                        let notification = build_proposal_rejected_notification(
                            &project_id,
                            prop,
                            reason,
                            current_revision,
                        );
                        let resp = RpcResponse::ok(
                            id,
                            json!({ "proposal_id": prop.id.0, "status": prop.status }),
                        );
                        (resp, notification)
                    }
                    Err(err) => {
                        let tool_err = ToolError::from_proposal_error(err);
                        let resp = RpcResponse::err(
                            id,
                            INTERNAL_ERROR,
                            tool_err.message,
                            Some(json!({ "code": tool_err.code })),
                        );
                        (resp, None)
                    }
                }
            };
            if let Some(notification) = notification {
                hub.publish(&notification);
            }
            response
        }
        "human.add_annotation" => {
            let target: AnnotationTarget = match params
                .get("target")
                .cloned()
                .ok_or_else(|| "target が必須です".to_owned())
                .and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()))
            {
                Ok(t) => t,
                Err(msg) => {
                    return RpcAction::Respond(RpcResponse::err(id, INVALID_PARAMS, msg, None));
                }
            };
            let comment = params.get("comment").and_then(Value::as_str).unwrap_or("");
            let attached_context = params
                .get("attached_context")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let (response, notification) = {
                let mut guard = shared.lock().expect("daemon state lock");
                let project_id = guard.project_id.clone();
                let policy = guard.policy;
                let current_revision = guard.session.revision().number.0;
                let mut ui = HumanReviewController::new(&mut guard.session);
                let ann = ui.add_annotation(target, comment, attached_context);
                let notification =
                    build_annotation_added_notification(&project_id, ann, current_revision, policy);
                let resp = RpcResponse::ok(
                    id,
                    json!({
                        "annotation_id": ann.id.0,
                        "base_revision": ann.base_revision.0,
                        "status": ann.status,
                    }),
                );
                (resp, notification)
            };
            hub.publish(&notification);
            response
        }
        "human.apply_direct_edit" => {
            let edit: Edit = match params
                .get("edit")
                .cloned()
                .ok_or_else(|| "edit が必須です".to_owned())
                .and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()))
            {
                Ok(e) => e,
                Err(msg) => {
                    return RpcAction::Respond(RpcResponse::err(id, INVALID_PARAMS, msg, None));
                }
            };
            let mut guard = shared.lock().expect("daemon state lock");
            match HumanReviewController::new(&mut guard.session).apply_direct_edit(edit) {
                Ok(Some((rev, _))) => RpcResponse::ok(
                    id,
                    json!({
                        "changed": true,
                        "revision": rev.number.0,
                        "state_digest": rev.state_digest.0,
                        "actor": "human",
                    }),
                ),
                Ok(None) => RpcResponse::ok(id, json!({ "changed": false, "actor": "human" })),
                Err(err) => {
                    let tool_err = ToolError::from_proposal_error(err);
                    RpcResponse::err(
                        id,
                        INTERNAL_ERROR,
                        tool_err.message,
                        Some(json!({ "code": tool_err.code })),
                    )
                }
            }
        }
        "human.list_export_jobs" => {
            let guard = shared.lock().expect("daemon state lock");
            let jobs: Vec<Value> = guard
                .session
                .export_jobs()
                .iter()
                .map(serialize_export_job_for_ui)
                .collect();
            RpcResponse::ok(
                id,
                json!({
                    "revision": guard.session.revision().number.0,
                    "export_jobs": jobs,
                }),
            )
        }
        "human.approve_export" => {
            let Some(job_id) = params.get("export_job_id").and_then(Value::as_str) else {
                return RpcAction::Respond(RpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "export_job_id が必須です",
                    None,
                ));
            };
            let output_override = params
                .get("output_path")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .map(PathBuf::from);
            let mut guard = shared.lock().expect("daemon state lock");
            match HumanReviewController::new(&mut guard.session)
                .approve_export_job(&ExportJobId(job_id.to_owned()), output_override)
            {
                Ok(job) => RpcResponse::ok(id, serialize_export_job_for_ui(job)),
                Err(err) => {
                    let tool_err = ToolError::from_proposal_error(err);
                    RpcResponse::err(
                        id,
                        INTERNAL_ERROR,
                        tool_err.message,
                        Some(json!({ "code": tool_err.code })),
                    )
                }
            }
        }
        "human.reject_export" => {
            let Some(job_id) = params.get("export_job_id").and_then(Value::as_str) else {
                return RpcAction::Respond(RpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "export_job_id が必須です",
                    None,
                ));
            };
            let reason = params.get("reason").and_then(Value::as_str).unwrap_or("");
            let mut guard = shared.lock().expect("daemon state lock");
            match HumanReviewController::new(&mut guard.session)
                .reject_export_job(&ExportJobId(job_id.to_owned()), reason)
            {
                Ok(job) => RpcResponse::ok(id, serialize_export_job_for_ui(job)),
                Err(err) => {
                    let tool_err = ToolError::from_proposal_error(err);
                    RpcResponse::err(
                        id,
                        INTERNAL_ERROR,
                        tool_err.message,
                        Some(json!({ "code": tool_err.code })),
                    )
                }
            }
        }
        other => RpcResponse::err(
            id,
            METHOD_NOT_FOUND,
            format!("未対応のメソッドです: {other}"),
            None,
        ),
    };
    RpcAction::Respond(response)
}

pub fn validate_project_path(path: &Path) -> Result<()> {
    ensure!(
        path.is_file(),
        "プロジェクト JSON が見つかりません ({})",
        path.display()
    );
    Ok(())
}

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn serialize_export_job_for_ui(job: &ExportJob) -> Value {
    json!({
        "export_job_id": job.id.0,
        "locked_revision": job.locked_revision.0,
        "locked_state_digest": job.locked_state_digest.0,
        "approval_mode": job.approval_mode,
        "status": job.status,
        "output_path": job
            .final_output_path
            .as_ref()
            .or(job.output_path.as_ref())
            .map(|p| p.display().to_string()),
        "resolved_settings": job.resolved_settings,
        "error": job.error,
    })
}

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn serialize_proposal_for_ui(proposal: &Proposal, committed: &Project, clip: ClipRange) -> Value {
    let changes: Vec<Value> = proposal
        .operations
        .iter()
        .enumerate()
        .map(|(operation_index, edit)| describe_edit_change(operation_index, edit, committed, clip))
        .collect();
    let evidence = proposal.evidence.as_ref().map(|ev| {
        json!({
            "evidence_id": ev.id.0,
            "proposal_version": ev.proposal_version,
            "base_revision": ev.base_revision.0,
            "overall_status": ev.overall_status,
            "review_hotspots_us": ev.review_hotspots_us,
            "results": ev.results.iter().map(|r| {
                json!({
                    "kind": r.kind,
                    "status": r.status,
                    "detail": r.detail,
                    "metrics": r.metrics,
                })
            }).collect::<Vec<_>>(),
        })
    });
    json!({
        "proposal_id": proposal.id.0,
        "proposal_version": proposal.version,
        "status": proposal.status,
        "base_revision": proposal.base_revision.0,
        "summary": proposal.summary,
        "rationale": proposal.rationale,
        "review_note": proposal.review_note,
        "focus_timestamps_us": proposal.focus_timestamps_us,
        "annotation_ids": proposal.annotation_ids.iter().map(|a| a.0.clone()).collect::<Vec<_>>(),
        "reject_reason": proposal.reject_reason,
        "committed_revision": proposal.committed_revision.map(|r| r.0),
        "changes": changes,
        "evidence": evidence,
    })
}

#[cfg_attr(not(any(unix, windows)), allow(dead_code))]
fn describe_edit_change(
    operation_index: usize,
    edit: &Edit,
    committed: &Project,
    clip: ClipRange,
) -> Value {
    let format_sec = |us: i64| format!("{:.2}s", us as f64 / 1_000_000.0);
    match edit {
        Edit::Caption {
            row,
            id,
            speaker,
            text,
        } => {
            let current = committed.captions.get(*row).filter(|c| c.id == *id);
            let target_ts = current
                .map(|c| media::caption_times(committed, clip, c).0)
                .unwrap_or(0);
            let before = current
                .map(|c| format!("{}: {}", c.speaker, c.text))
                .unwrap_or_default();
            json!({
                "operation_index": operation_index,
                "kind": "caption",
                "target_label": format!("字幕 {id}"),
                "target_timestamp_us": target_ts,
                "before": before,
                "after": format!("{speaker}: {text}"),
            })
        }
        Edit::CaptionTiming {
            row,
            id,
            start_us,
            end_us,
        } => {
            let current = committed.captions.get(*row).filter(|c| c.id == *id);
            let to_tl = |us: i64| {
                if committed.captions_use_source_time {
                    (us - clip.source_start_us).max(0)
                } else {
                    us
                }
            };
            let after_tl_start = to_tl(*start_us);
            let after_tl_end = to_tl(*end_us);
            let before = current
                .map(|c| {
                    let (b_start, b_end, _, _) = media::caption_times(committed, clip, c);
                    format!("{} - {}", format_sec(b_start), format_sec(b_end))
                })
                .unwrap_or_default();
            json!({
                "operation_index": operation_index,
                "kind": "caption_timing",
                "target_label": format!("字幕 {id}"),
                "target_timestamp_us": after_tl_start,
                "before": before,
                "after": format!("{} - {}", format_sec(after_tl_start), format_sec(after_tl_end)),
            })
        }
        Edit::AudioTrackGain {
            track_index,
            track_name,
            gain,
        } => {
            let before_db = committed
                .audio
                .get(*track_index)
                .map(|t| linear_gain_to_db(t.gain))
                .unwrap_or(0.0);
            let after_db = linear_gain_to_db(*gain);
            json!({
                "operation_index": operation_index,
                "kind": "audio_track_gain",
                "target_label": format!("音声 {track_name}"),
                "target_timestamp_us": 0,
                "before": format!("{before_db:+.1} dB"),
                "after": format!("{after_db:+.1} dB"),
            })
        }
        Edit::Clip(range) | Edit::ClipWithCaptionBasis { range, .. } => {
            let before = committed
                .clip
                .map(|r| {
                    format!(
                        "{} - {}",
                        format_sec(r.source_start_us),
                        format_sec(r.source_end_us)
                    )
                })
                .unwrap_or_else(|| "全尺".to_owned());
            let after = range
                .map(|r| {
                    format!(
                        "{} - {}",
                        format_sec(r.source_start_us),
                        format_sec(r.source_end_us)
                    )
                })
                .unwrap_or_else(|| "全尺".to_owned());
            json!({
                "operation_index": operation_index,
                "kind": "clip",
                "target_label": "クリップ範囲",
                "target_timestamp_us": 0,
                "before": before,
                "after": after,
            })
        }
        Edit::SubtitleStyle(_) => json!({
            "operation_index": operation_index,
            "kind": "subtitle_style",
            "target_label": "字幕スタイル",
            "target_timestamp_us": 0,
            "before": "現在スタイル",
            "after": "更新スタイル",
        }),
        Edit::AudioTrackOffset {
            track_index,
            track_name,
            offset_us,
        } => {
            let before_us = committed
                .audio
                .get(*track_index)
                .map(|t| t.offset_us)
                .unwrap_or(0);
            json!({
                "operation_index": operation_index,
                "kind": "audio_track_offset",
                "target_label": format!("音声 {track_name}"),
                "target_timestamp_us": 0,
                "before": format!("{} us", before_us),
                "after": format!("{} us", offset_us),
            })
        }
        Edit::AudioTrackMute { track_name, muted } => json!({
            "operation_index": operation_index,
            "kind": "audio_track_mute",
            "target_label": format!("音声 {track_name}"),
            "target_timestamp_us": 0,
            "before": if committed.is_audio_track_muted(track_name) { "ミュート" } else { "有効" },
            "after": if *muted { "ミュート" } else { "有効" },
        }),
        Edit::VideoClipSlot { clip_id, clip } => {
            let target_ts = clip.as_ref().map(|c| c.timeline_start_us).unwrap_or(0);
            let after = clip
                .as_ref()
                .map(|c| {
                    format!(
                        "{}-{} @{} ({:.2}x)",
                        format_sec(c.source_start_us),
                        format_sec(c.source_end_us),
                        format_sec(c.timeline_start_us),
                        c.speed
                    )
                })
                .unwrap_or_else(|| "削除".to_owned());
            json!({
                "operation_index": operation_index,
                "kind": "video_clip",
                "target_label": format!("映像クリップ {clip_id}"),
                "target_timestamp_us": target_ts,
                "before": "変更前",
                "after": after,
            })
        }
        Edit::AudioClipSlot { clip_id, clip } => {
            let target_ts = clip.as_ref().map(|c| c.timeline_start_us).unwrap_or(0);
            json!({
                "operation_index": operation_index,
                "kind": "audio_clip",
                "target_label": format!("音声クリップ {clip_id}"),
                "target_timestamp_us": target_ts,
                "before": "変更前",
                "after": if clip.is_some() { "更新" } else { "削除" },
            })
        }
        Edit::CaptionSlot {
            caption_id,
            caption,
        } => {
            let target_ts = caption.as_ref().map(|c| c.start_us).unwrap_or(0);
            json!({
                "operation_index": operation_index,
                "kind": "caption_slot",
                "target_label": format!("字幕 {caption_id}"),
                "target_timestamp_us": target_ts,
                "before": "変更前",
                "after": caption.as_ref().map(|c| c.text.clone()).unwrap_or_else(|| "削除".to_owned()),
            })
        }
        Edit::ScopedSubtitleStyle { scope, .. } => json!({
            "operation_index": operation_index,
            "kind": "scoped_subtitle_style",
            "target_label": format!("字幕スタイル ({})", scope.dependency_key()),
            "target_timestamp_us": 0,
            "before": "変更前",
            "after": "更新スタイル",
        }),
        Edit::GraphNodeSlot { node_id, node, .. } => json!({
            "operation_index": operation_index,
            "kind": "graph_node",
            "target_label": format!("処理ノード {node_id}"),
            "target_timestamp_us": 0,
            "before": "変更前",
            "after": node.as_ref().map(|n| n.filter.clone()).unwrap_or_else(|| "削除".to_owned()),
        }),
        Edit::GraphConnectionSlot {
            connection,
            present,
        } => json!({
            "operation_index": operation_index,
            "kind": "graph_connection",
            "target_label": format!("接続 {} -> {}", connection.from_node_id, connection.to_node_id),
            "target_timestamp_us": 0,
            "before": if *present { "未接続" } else { "接続済み" },
            "after": if *present { "接続" } else { "解除" },
        }),
        Edit::VideoCanvas(canvas) => json!({
            "operation_index": operation_index,
            "kind": "video_canvas",
            "target_label": "映像キャンバス",
            "target_timestamp_us": 0,
            "before": committed.canvas.aspect_ratio.as_str(),
            "after": canvas.aspect_ratio.as_str(),
        }),
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::rpc::call_unix_rpc;
    #[cfg(unix)]
    use meditor_core::{
        export::ffmpeg_on_path,
        project::{Caption, SECOND, Track},
    };
    #[cfg(unix)]
    use std::process::{Command, Stdio};

    #[cfg(unix)]
    fn create_test_fixture(dir: &Path) -> Result<PathBuf> {
        let video_path = dir.join("sample.mp4");
        let status = Command::new(ffmpeg_on_path()?)
            .args([
                "-hide_banner",
                "-loglevel",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc=duration=4:size=640x360:rate=30",
                "-c:v",
                "libx264",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&video_path)
            .stdin(Stdio::null())
            .status()?;
        ensure!(status.success(), "failed to generate test video");

        let wav_path = dir.join("voice.wav");
        let spec = hound::WavSpec {
            channels: 2,
            sample_rate: 48_000,
            bits_per_sample: 16,
            sample_format: hound::SampleFormat::Int,
        };
        let mut writer = hound::WavWriter::create(&wav_path, spec)?;
        for frame in 0..(4 * 48_000) {
            let t = frame as f64 / 48_000.0;
            let sample = if (1.5..3.0).contains(&t) {
                let wave = (2.0 * std::f64::consts::PI * 440.0 * t).sin();
                (wave * 32_760.0).round() as i16
            } else {
                0
            };
            writer.write_sample(sample)?;
            writer.write_sample(sample)?;
        }
        writer.finalize()?;

        let mut project = Project::new(
            video_path,
            vec![Track {
                path: wav_path,
                name: "voice".into(),
                offset_us: 0,
                gain: 1.5, // +3.52 dB so the burst clips.
            }],
        )?;
        // Subtitle starts 300ms early (1.2s instead of 1.5s speech onset).
        project.captions.push(Caption {
            id: "sub_01".into(),
            start_us: 1_200_000,
            end_us: 3_000_000,
            speaker: "話者A".into(),
            text: "テスト発話".into(),
        });
        let project_path = dir.join("fixture.json");
        project.save(&project_path)?;
        Ok(project_path)
    }

    #[cfg(unix)]
    #[test]
    fn daemon_measures_real_audio_and_frames_over_unix_socket() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project_path = create_test_fixture(dir.path())?;
        let socket_path = dir.path().join("meditor.sock");
        let state =
            LoadedDaemonSession::open(&project_path, None, DataDisclosurePolicy::default())?;
        let mut handle = spawn_daemon(state, socket_path.clone())?;

        let ping = call_unix_rpc(&socket_path, "daemon.ping", json!({}))?;
        assert_eq!(ping.result.unwrap()["ok"], true);

        let loud_resp = call_unix_rpc(
            &socket_path,
            "mcp.tools.call",
            json!({
                "name": "measure_audio_loudness",
                "arguments": {
                    "target": { "kind": "committed" },
                    "time_basis": "timeline",
                    "range_us": [0, 4 * SECOND],
                    "scope": "mix"
                }
            }),
        )?;
        let loud_text = loud_resp.result.unwrap()["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_owned();
        let loud_json: Value = serde_json::from_str(&loud_text)?;
        assert!(loud_json["standard"].as_str().unwrap().contains("BS.1770"));
        let tp = loud_json["measurements"]["mix"]["true_peak_dbtp"]
            .as_f64()
            .unwrap();
        assert!(tp > 0.0, "expected clipping true peak > 0 dBTP, got {tp}");
        let spans = loud_json["measurements"]["mix"]["clipping_spans"]
            .as_array()
            .unwrap();
        assert!(!spans.is_empty(), "expected non-empty clipping spans");

        let frame_resp = call_unix_rpc(
            &socket_path,
            "mcp.tools.call",
            json!({
                "name": "inspect_video_frame",
                "arguments": {
                    "timestamps_us": [1_500_000, 2_500_000],
                    "width": 320,
                    "format": "jpeg",
                    "layout": "contact_sheet"
                }
            }),
        )?;
        let content = frame_resp.result.unwrap()["content"]
            .as_array()
            .unwrap()
            .clone();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["mimeType"], "image/jpeg");
        assert!(!content[0]["data"].as_str().unwrap().is_empty());

        let meta: Value = serde_json::from_str(content[1]["text"].as_str().unwrap())?;
        assert_eq!(meta["layout"], "contact_sheet");
        assert_eq!(meta["frames"].as_array().unwrap().len(), 2);
        assert_eq!(meta["frames"][0]["active_subtitles"][0]["id"], "sub_01");

        handle.stop();
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn ui_render_audio_window_returns_the_mix_as_playable_pcm() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project_path = create_test_fixture(dir.path())?;
        let socket_path = dir.path().join("meditor_audio_window.sock");
        let state =
            LoadedDaemonSession::open(&project_path, None, DataDisclosurePolicy::default())?;
        let mut handle = spawn_daemon(state, socket_path.clone())?;

        let resp = call_unix_rpc(
            &socket_path,
            "ui.render_audio_window",
            json!({ "start_us": 1_000_000, "end_us": 2_000_000 }),
        )?;
        let result = resp.result.expect("audio window result");
        assert_eq!(result["sample_rate"], 48_000);
        assert_eq!(result["channels"], 2);
        let pcm = BASE64.decode(result["pcm_s16le_base64"].as_str().unwrap())?;
        assert_eq!(pcm.len(), 48_000 * 2 * 2, "one second of stereo s16le");
        let peak = pcm
            .as_chunks::<2>()
            .0
            .iter()
            .map(|b| i16::from_le_bytes(*b).unsigned_abs())
            .max()
            .unwrap();
        assert!(
            peak > 1_000,
            "the fixture speech burst must be audible, peak {peak}"
        );

        let empty = call_unix_rpc(
            &socket_path,
            "ui.render_audio_window",
            json!({ "start_us": 2_000_000, "end_us": 2_000_000 }),
        )?;
        assert_eq!(
            empty.error.expect("empty window is rejected").code,
            INVALID_PARAMS
        );

        let tools = call_unix_rpc(&socket_path, "mcp.tools.list", json!({}))?;
        assert!(
            !tools.result.unwrap()["tools"]
                .as_array()
                .unwrap()
                .iter()
                .any(|t| t["name"].as_str().unwrap_or("").contains("audio_window"))
        );

        handle.stop();
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn human_list_proposals_returns_changes_and_evidence_without_exposing_on_mcp() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project_path = create_test_fixture(dir.path())?;
        let socket_path = dir.path().join("meditor_list_proposals.sock");
        let state =
            LoadedDaemonSession::open(&project_path, None, DataDisclosurePolicy::default())?;
        let mut handle = spawn_daemon(state, socket_path.clone())?;

        let tools_resp = call_unix_rpc(&socket_path, "mcp.tools.list", json!({}))?;
        let tools = tools_resp.result.unwrap()["tools"]
            .as_array()
            .unwrap()
            .clone();
        assert!(!tools.iter().any(|t| {
            let name = t["name"].as_str().unwrap_or("");
            name.contains("accept") || name.starts_with("human.")
        }));

        let state_resp = call_unix_rpc(
            &socket_path,
            "mcp.tools.call",
            json!({ "name": "inspect_project_state", "arguments": {} }),
        )?;
        let state_json: Value = serde_json::from_str(
            state_resp.result.unwrap()["content"][0]["text"]
                .as_str()
                .unwrap(),
        )?;
        let digest = state_json["state_digest"].as_str().unwrap().to_owned();

        let window_resp = call_unix_rpc(
            &socket_path,
            "mcp.tools.call",
            json!({ "name": "read_timeline_window", "arguments": { "range_us": [0, 4 * SECOND] } }),
        )?;
        let window_json: Value = serde_json::from_str(
            window_resp.result.unwrap()["content"][0]["text"]
                .as_str()
                .unwrap(),
        )?;
        assert_eq!(window_json["subtitles"][0]["row"], 0);

        let ann_resp = call_unix_rpc(
            &socket_path,
            "human.add_annotation",
            json!({
                "target": { "kind": "subtitle", "subtitle_id": "sub_01" },
                "comment": "開始が早い",
                "attached_context": { "onset_delta_us": -300_000 }
            }),
        )?;
        let ann_id = ann_resp.result.unwrap()["annotation_id"]
            .as_str()
            .unwrap()
            .to_owned();

        let prop_resp = call_unix_rpc(
            &socket_path,
            "mcp.tools.call",
            json!({
                "name": "propose_edits",
                "arguments": {
                    "base_revision": 1,
                    "expected_digests": { "timeline": digest },
                    "summary": "字幕開始を 1.50s へ補正",
                    "rationale": "発話立ち上がりに合わせる",
                    "annotation_ids": [ann_id],
                    "operations": [
                        { "op": "subtitle.update", "subtitle_id": "sub_01", "start_us": 1_500_000, "end_us": 3_000_000 },
                        { "op": "audio.set_track_gain", "track_id": "voice", "gain_db": -2.0 }
                    ]
                }
            }),
        )?;
        let prop_json: Value = serde_json::from_str(
            prop_resp.result.unwrap()["content"][0]["text"]
                .as_str()
                .unwrap(),
        )?;
        let proposal_id = prop_json["proposal_id"].as_str().unwrap().to_owned();

        let verify_resp = call_unix_rpc(
            &socket_path,
            "mcp.tools.call",
            json!({
                "name": "verify_proposal",
                "arguments": {
                    "proposal_id": proposal_id,
                    "checks": [{ "kind": "subtitle_overlap_and_layout" }]
                }
            }),
        )?;
        let verify_json: Value = serde_json::from_str(
            verify_resp.result.unwrap()["content"][0]["text"]
                .as_str()
                .unwrap(),
        )?;
        let evidence_id = verify_json["evidence_id"].as_str().unwrap().to_owned();

        let _ = call_unix_rpc(
            &socket_path,
            "mcp.tools.call",
            json!({
                "name": "submit_proposal_for_review",
                "arguments": {
                    "proposal_id": proposal_id,
                    "evidence_id": evidence_id,
                    "review_note": "確認してください",
                    "focus_timestamps_us": [1_500_000]
                }
            }),
        )?;

        let list_resp = call_unix_rpc(
            &socket_path,
            "human.list_proposals",
            json!({ "only_open": true }),
        )?;
        assert!(
            list_resp.error.is_none(),
            "human.list_proposals returned error: {:?}",
            list_resp.error
        );
        let list_result = list_resp.result.unwrap();
        assert_eq!(list_result["open_annotation_count"], 1);
        let proposals = list_result["proposals"].as_array().unwrap();
        assert_eq!(proposals.len(), 1);
        assert_eq!(proposals[0]["proposal_id"], proposal_id);
        assert_eq!(proposals[0]["status"], "pending_review");
        assert_eq!(proposals[0]["review_note"], "確認してください");
        assert_eq!(proposals[0]["changes"].as_array().unwrap().len(), 2);
        assert_eq!(proposals[0]["changes"][0]["kind"], "caption_timing");
        assert_eq!(proposals[0]["changes"][0]["target_timestamp_us"], 1_500_000);
        assert_eq!(proposals[0]["changes"][1]["kind"], "audio_track_gain");
        assert_eq!(proposals[0]["evidence"]["overall_status"], "pass");

        let direct_resp = call_unix_rpc(
            &socket_path,
            "human.apply_direct_edit",
            json!({
                "edit": {
                    "kind": "caption_timing",
                    "value": {
                        "row": 0,
                        "id": "sub_01",
                        "start_us": 1_300_000,
                        "end_us": 3_000_000
                    }
                }
            }),
        )?;
        let direct_result = direct_resp.result.unwrap();
        assert_eq!(direct_result["changed"], true);
        assert_eq!(direct_result["revision"], 2);
        assert_eq!(direct_result["actor"], "human");

        handle.stop();
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn request_export_rejects_proposals_parks_for_human_approval_and_exports_mp4() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project_path = create_test_fixture(dir.path())?;
        let socket_path = dir.path().join("meditor_export.sock");
        let state =
            LoadedDaemonSession::open(&project_path, None, DataDisclosurePolicy::default())?;
        let mut handle = spawn_daemon(state, socket_path.clone())?;

        // 1. Proposal target is rejected
        let rej = call_unix_rpc(
            &socket_path,
            "mcp.tools.call",
            json!({
                "name": "request_export",
                "arguments": {
                    "committed_revision": 1,
                    "target": { "kind": "proposal", "proposal_id": "prop_001" }
                }
            }),
        )?;
        assert_eq!(rej.result.unwrap()["isError"], true);

        // 2. confirm_before_export (default) parks as pending_user_approval
        let out_mp4 = dir.path().join("approved_out.mp4");
        let req = call_unix_rpc(
            &socket_path,
            "mcp.tools.call",
            json!({
                "name": "request_export",
                "arguments": {
                    "committed_revision": 1,
                    "output_path": out_mp4.to_str().unwrap(),
                    "preset": "compact",
                    "aspect_ratio": "9:16",
                    "burn_subtitles": true
                }
            }),
        )?;
        let req_res = req.result.unwrap();
        assert_eq!(req_res["isError"], false);
        let req_json: Value =
            serde_json::from_str(req_res["content"][0]["text"].as_str().unwrap())?;
        assert_eq!(req_json["status"], "pending_user_approval");
        assert!(!out_mp4.exists());
        let job_id = req_json["export_job_id"].as_str().unwrap().to_owned();

        // 3. Human UI lists and approves the export job
        let list = call_unix_rpc(&socket_path, "human.list_export_jobs", json!({}))?;
        assert_eq!(
            list.result.unwrap()["export_jobs"][0]["export_job_id"],
            job_id
        );

        let approved = call_unix_rpc(
            &socket_path,
            "human.approve_export",
            json!({ "export_job_id": job_id }),
        )?;
        let app_json = approved.result.unwrap();
        assert_eq!(app_json["status"], "succeeded");
        assert!(out_mp4.is_file());
        let probed = media::probe_video_info(&out_mp4)?;
        assert_eq!((probed.width, probed.height), (720, 1280));

        // 4. export_immediately writes MP4 directly
        let imm_mp4 = dir.path().join("immediate_out.mp4");
        let imm = call_unix_rpc(
            &socket_path,
            "mcp.tools.call",
            json!({
                "name": "request_export",
                "arguments": {
                    "committed_revision": 1,
                    "output_path": imm_mp4.to_str().unwrap(),
                    "preset": "compact",
                    "aspect_ratio": "source",
                    "burn_subtitles": true,
                    "approval_mode": "export_immediately"
                }
            }),
        )?;
        let imm_res = imm.result.unwrap();
        assert_eq!(imm_res["isError"], false);
        let imm_json: Value =
            serde_json::from_str(imm_res["content"][0]["text"].as_str().unwrap())?;
        assert_eq!(imm_json["status"], "succeeded");
        assert!(imm_mp4.is_file());

        handle.stop();
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn rpc_stream_supports_persistent_calls_and_rejects_duplicate_daemon() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let project_path = create_test_fixture(dir.path())?;
        let socket_path = dir.path().join("persistent.sock");
        let state =
            LoadedDaemonSession::open(&project_path, None, DataDisclosurePolicy::default())?;
        let mut handle = spawn_daemon(state, socket_path.clone())?;

        let dup_state =
            LoadedDaemonSession::open(&project_path, None, DataDisclosurePolicy::default())?;
        let dup_err = spawn_daemon(dup_state, socket_path.clone())
            .err()
            .expect("second daemon on same endpoint must fail");
        assert!(dup_err.to_string().contains("既に稼働しています"));

        let mut stream = RpcStream::connect(&socket_path)?;
        let ping1 = stream.call("daemon.ping", json!({}))?;
        assert_eq!(ping1.result.unwrap()["ok"], true);
        let ping2 = stream.call("daemon.ping", json!({}))?;
        assert_eq!(ping2.result.unwrap()["revision"], 1);
        drop(stream);

        let via_call_rpc = crate::rpc::call_rpc(&socket_path, "daemon.ping", json!({}))?;
        assert_eq!(via_call_rpc.result.unwrap()["ok"], true);

        handle.stop();
        Ok(())
    }
}
