//! `meditord` — local editing core daemon for meditor (DESIGN.md §1.3).
//!
//! # Project opening model (Phase 1 MVP)
//!
//! A `meditord` process opens a single v1/v2 project JSON passed via `--project <path>`
//! (or `MEDITOR_PROJECT`). Its `project_id` is derived from the project file stem
//! (sanitized to ASCII alphanumerics, `-`, `_`), and can be overridden with
//! `--project-id <id>` (or `MEDITOR_PROJECT_ID`).
//!
//! # Local IPC endpoint
//!
//! `meditord` listens on a local-only Unix domain socket (`0o600` permissions) at
//! `--socket <path>` / `MEDITOR_SOCKET` / `$XDG_RUNTIME_DIR/meditor.sock` and serves
//! newline-delimited JSON-RPC 2.0 requests.
//!
//! - `mcp.tools.list` and `mcp.tools.call` are routed strictly through
//!   [`meditor_core::proposal::McpProposalService`]; approval (`accept`) is never exposed.
//! - `human.*` internal RPCs (`human.accept_proposal`, `human.reject_proposal`,
//!   `human.add_annotation`, `human.apply_direct_edit`) are reserved for the Phase 2
//!   human check UI and are completely separate from the MCP tool surface.

#![forbid(unsafe_code)]

pub mod media;
pub mod rpc;
pub mod tools;

#[cfg(not(unix))]
use crate::rpc::UNSUPPORTED_TRANSPORT_ERROR;
use crate::{
    media::{VideoProbeInfo, probe_video_info},
    rpc::{
        INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, JSONRPC_VERSION, METHOD_NOT_FOUND,
        PARSE_ERROR, RpcRequest, RpcResponse,
    },
    tools::{ToolCallOutput, ToolError},
};
#[cfg(unix)]
use anyhow::Context;
use anyhow::{Result, bail, ensure};
use meditor_core::{
    history::Edit,
    human_review::HumanReviewController,
    project::Project,
    proposal::{
        AnnotationTarget, DataDisclosurePolicy, EditingSession, McpProposalService, ProposalId,
    },
};
use serde_json::{Value, json};
#[cfg(unix)]
use std::{
    fs,
    io::{BufRead, BufReader, Write},
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    thread,
};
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
        Ok(Self {
            project_id,
            project_path,
            video_info,
            policy,
            session,
        })
    }

    pub fn handle_mcp_tool_call(&mut self, name: &str, args: &Value) -> ToolCallOutput {
        let mut mcp = McpProposalService::new(&mut self.session);
        tools::dispatch_tool(
            &self.project_id,
            &self.video_info,
            self.policy,
            &mut mcp,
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
    #[cfg(unix)]
    shutdown: Arc<AtomicBool>,
    #[cfg(unix)]
    join: Option<thread::JoinHandle<()>>,
}

impl DaemonHandle {
    pub fn stop(&mut self) {
        #[cfg(unix)]
        {
            self.shutdown.store(true, Ordering::SeqCst);
            let _ = UnixStream::connect(&self.socket_path);
            if let Some(handle) = self.join.take() {
                let _ = handle.join();
            }
            let _ = fs::remove_file(&self.socket_path);
        }
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Binds the Unix domain socket and starts serving JSON-RPC 2.0 requests in a background thread.
#[cfg(unix)]
pub fn spawn_daemon(state: LoadedDaemonSession, socket_path: PathBuf) -> Result<DaemonHandle> {
    let listener = bind_unix_socket(&socket_path)?;
    let shared = Arc::new(Mutex::new(state));
    let shutdown = Arc::new(AtomicBool::new(false));
    let shutdown_loop = Arc::clone(&shutdown);
    let socket_cleanup = socket_path.clone();

    let join = thread::spawn(move || {
        serve_listener(listener, shared, shutdown_loop, &socket_cleanup);
    });

    Ok(DaemonHandle {
        socket_path,
        shutdown,
        join: Some(join),
    })
}

/// Fails fast on non-Unix platforms because Phase 1 transport is Unix-domain-socket only.
#[cfg(not(unix))]
pub fn spawn_daemon(_state: LoadedDaemonSession, _socket_path: PathBuf) -> Result<DaemonHandle> {
    bail!(UNSUPPORTED_TRANSPORT_ERROR)
}

/// Runs the daemon blocking on the current thread until `daemon.shutdown` is received.
#[cfg(unix)]
pub fn run_daemon_blocking(state: LoadedDaemonSession, socket_path: &Path) -> Result<()> {
    let listener = bind_unix_socket(socket_path)?;
    let shared = Arc::new(Mutex::new(state));
    let shutdown = Arc::new(AtomicBool::new(false));
    serve_listener(listener, shared, shutdown, socket_path);
    let _ = fs::remove_file(socket_path);
    Ok(())
}

/// Fails fast on non-Unix platforms because Phase 1 transport is Unix-domain-socket only.
#[cfg(not(unix))]
pub fn run_daemon_blocking(_state: LoadedDaemonSession, _socket_path: &Path) -> Result<()> {
    bail!(UNSUPPORTED_TRANSPORT_ERROR)
}

#[cfg(unix)]
fn bind_unix_socket(socket_path: &Path) -> Result<UnixListener> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent)?;
    }
    if socket_path.exists() {
        if UnixStream::connect(socket_path).is_ok() {
            bail!(
                "別の meditord インスタンスが既に稼働しています ({})",
                socket_path.display()
            );
        }
        fs::remove_file(socket_path).with_context(|| {
            format!(
                "古いソケットファイルを削除できません ({})",
                socket_path.display()
            )
        })?;
    }
    let listener = UnixListener::bind(socket_path).with_context(|| {
        format!(
            "Unix ソケットをバインドできません ({})",
            socket_path.display()
        )
    })?;
    fs::set_permissions(socket_path, fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[cfg(unix)]
fn serve_listener(
    listener: UnixListener,
    shared: Arc<Mutex<LoadedDaemonSession>>,
    shutdown: Arc<AtomicBool>,
    socket_path: &Path,
) {
    for incoming in listener.incoming() {
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
        let Ok(stream) = incoming else {
            continue;
        };
        let state = Arc::clone(&shared);
        let flag = Arc::clone(&shutdown);
        let sock = socket_path.to_path_buf();
        thread::spawn(move || {
            let _ = handle_connection(stream, state, flag, &sock);
        });
    }
}

#[cfg(unix)]
fn handle_connection(
    stream: UnixStream,
    shared: Arc<Mutex<LoadedDaemonSession>>,
    shutdown: Arc<AtomicBool>,
    socket_path: &Path,
) -> Result<()> {
    let mut writer = stream.try_clone()?;
    let reader = BufReader::new(stream);
    for line_result in reader.lines() {
        let line = line_result?;
        if line.trim().is_empty() {
            continue;
        }
        let response = handle_rpc_line(&line, &shared, &shutdown, socket_path);
        if let Some(resp) = response {
            let mut encoded = serde_json::to_string(&resp)?;
            encoded.push('\n');
            writer.write_all(encoded.as_bytes())?;
            writer.flush()?;
        }
        if shutdown.load(Ordering::SeqCst) {
            break;
        }
    }
    Ok(())
}

#[cfg_attr(not(unix), allow(dead_code))]
fn handle_rpc_line(
    line: &str,
    shared: &Arc<Mutex<LoadedDaemonSession>>,
    shutdown: &Arc<AtomicBool>,
    socket_path: &Path,
) -> Option<RpcResponse> {
    match serde_json::from_str::<RpcRequest>(line) {
        Ok(req) => dispatch_rpc(req, shared, shutdown, socket_path),
        Err(err) => Some(RpcResponse::err(
            Value::Null,
            PARSE_ERROR,
            format!("JSON 解析エラー: {err}"),
            None,
        )),
    }
}

#[cfg_attr(not(unix), allow(dead_code))]
fn dispatch_rpc(
    req: RpcRequest,
    shared: &Arc<Mutex<LoadedDaemonSession>>,
    shutdown: &Arc<AtomicBool>,
    socket_path: &Path,
) -> Option<RpcResponse> {
    let id = req.id?;
    if req.jsonrpc != JSONRPC_VERSION {
        return Some(RpcResponse::err(
            id,
            INVALID_REQUEST,
            "jsonrpc は \"2.0\" である必要があります",
            None,
        ));
    }
    let params = req.params.unwrap_or_else(|| json!({}));

    match req.method.as_str() {
        "daemon.ping" => {
            let guard = shared.lock().expect("daemon state lock");
            Some(RpcResponse::ok(
                id,
                json!({
                    "ok": true,
                    "pid": std::process::id(),
                    "project_id": guard.project_id,
                    "revision": guard.session.revision().number.0,
                }),
            ))
        }
        "daemon.shutdown" => {
            shutdown.store(true, Ordering::SeqCst);
            #[cfg(unix)]
            let _ = UnixStream::connect(socket_path);
            #[cfg(not(unix))]
            let _ = socket_path;
            Some(RpcResponse::ok(id, json!({ "ok": true })))
        }
        "daemon.policy.get" => {
            let guard = shared.lock().expect("daemon state lock");
            Some(RpcResponse::ok(
                id,
                serde_json::to_value(guard.policy).expect("policy serializes"),
            ))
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
            Some(RpcResponse::ok(
                id,
                serde_json::to_value(guard.policy).expect("policy serializes"),
            ))
        }
        "mcp.tools.list" => Some(RpcResponse::ok(
            id,
            json!({ "tools": tools::tool_definitions() }),
        )),
        "mcp.tools.call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(RpcResponse::err(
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
            Some(RpcResponse::ok(
                id,
                serde_json::to_value(output).expect("tool output serializes"),
            ))
        }
        // Internal human-only review RPCs (Phase 2 check UI surface, never exposed on MCP).
        "human.accept_proposal" => {
            let Some(pid) = params.get("proposal_id").and_then(Value::as_str) else {
                return Some(RpcResponse::err(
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
                Ok(outcome) => Some(RpcResponse::ok(
                    id,
                    json!({
                        "proposal_id": outcome.proposal_id.0,
                        "committed_revision": outcome.committed_revision.number.0,
                        "state_digest": outcome.committed_revision.state_digest.0,
                        "resolved_annotations": outcome.resolved_annotations.iter().map(|a| a.0.clone()).collect::<Vec<_>>(),
                    }),
                )),
                Err(err) => {
                    let tool_err = ToolError::from_proposal_error(err);
                    Some(RpcResponse::err(
                        id,
                        INTERNAL_ERROR,
                        tool_err.message,
                        Some(json!({ "code": tool_err.code, "details": tool_err.details })),
                    ))
                }
            }
        }
        "human.reject_proposal" => {
            let Some(pid) = params.get("proposal_id").and_then(Value::as_str) else {
                return Some(RpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "proposal_id が必須です",
                    None,
                ));
            };
            let reason = params.get("reason").and_then(Value::as_str).unwrap_or("");
            let mut guard = shared.lock().expect("daemon state lock");
            match HumanReviewController::new(&mut guard.session)
                .reject_proposal(&ProposalId(pid.to_owned()), reason)
            {
                Ok(prop) => Some(RpcResponse::ok(
                    id,
                    json!({ "proposal_id": prop.id.0, "status": prop.status }),
                )),
                Err(err) => {
                    let tool_err = ToolError::from_proposal_error(err);
                    Some(RpcResponse::err(
                        id,
                        INTERNAL_ERROR,
                        tool_err.message,
                        Some(json!({ "code": tool_err.code })),
                    ))
                }
            }
        }
        "human.add_annotation" => {
            let target: AnnotationTarget = match params
                .get("target")
                .cloned()
                .ok_or_else(|| "target が必須です".to_owned())
                .and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()))
            {
                Ok(t) => t,
                Err(msg) => return Some(RpcResponse::err(id, INVALID_PARAMS, msg, None)),
            };
            let comment = params.get("comment").and_then(Value::as_str).unwrap_or("");
            let attached_context = params
                .get("attached_context")
                .cloned()
                .unwrap_or_else(|| json!({}));
            let mut guard = shared.lock().expect("daemon state lock");
            let mut ui = HumanReviewController::new(&mut guard.session);
            let ann = ui.add_annotation(target, comment, attached_context);
            Some(RpcResponse::ok(
                id,
                json!({
                    "annotation_id": ann.id.0,
                    "base_revision": ann.base_revision.0,
                    "status": ann.status,
                }),
            ))
        }
        "human.apply_direct_edit" => {
            let edit: Edit = match params
                .get("edit")
                .cloned()
                .ok_or_else(|| "edit が必須です".to_owned())
                .and_then(|v| serde_json::from_value(v).map_err(|e| e.to_string()))
            {
                Ok(e) => e,
                Err(msg) => return Some(RpcResponse::err(id, INVALID_PARAMS, msg, None)),
            };
            let mut guard = shared.lock().expect("daemon state lock");
            match HumanReviewController::new(&mut guard.session).apply_direct_edit(edit) {
                Ok(Some((rev, _))) => Some(RpcResponse::ok(
                    id,
                    json!({
                        "changed": true,
                        "revision": rev.number.0,
                        "state_digest": rev.state_digest.0,
                    }),
                )),
                Ok(None) => Some(RpcResponse::ok(id, json!({ "changed": false }))),
                Err(err) => {
                    let tool_err = ToolError::from_proposal_error(err);
                    Some(RpcResponse::err(
                        id,
                        INTERNAL_ERROR,
                        tool_err.message,
                        Some(json!({ "code": tool_err.code })),
                    ))
                }
            }
        }
        other => Some(RpcResponse::err(
            id,
            METHOD_NOT_FOUND,
            format!("未対応のメソッドです: {other}"),
            None,
        )),
    }
}

/// Ensures `path` exists as a regular file before opening.
pub fn validate_project_path(path: &Path) -> Result<()> {
    ensure!(
        path.is_file(),
        "プロジェクト JSON が見つかりません ({})",
        path.display()
    );
    Ok(())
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

        // 4s stereo 48kHz WAV: silence [0..1.5s), loud burst with near-0dB peak [1.5..3.0s), silence [3.0..4.0s).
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
                gain: 1.5, // +3.52 dB -> clips during burst!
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
}
