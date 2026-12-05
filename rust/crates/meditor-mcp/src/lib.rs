//! Stdio MCP bridge between external clients and `meditord`.
//!
//! Forwards only the tools in [`McpProposalService::EXPOSED_TOOLS`]; proposal acceptance
//! (`accept`) is never exposed through this bridge.

#![forbid(unsafe_code)]

use anyhow::{Context, Result, bail};
use meditor_core::proposal::{DataDisclosurePolicy, McpProposalService};
use meditord::{
    notifications::{ANNOTATION_REQUEST_NOTIFICATION_METHOD, SUBSCRIBE_ANNOTATION_REQUESTS_RPC},
    rpc::{
        INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, JSONRPC_VERSION, METHOD_NOT_FOUND,
        PARSE_ERROR, RpcReader, RpcRequest, RpcResponse, RpcStream, call_rpc,
        ensure_transport_supported,
    },
    tools::{ToolCallOutput, ToolError},
};
use serde_json::{Value, json};
use std::{
    env,
    io::{BufRead, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2025-06-18", "2024-11-05"];
const INITIAL_RECONNECT_BACKOFF: Duration = Duration::from_millis(100);
const MAX_RECONNECT_BACKOFF: Duration = Duration::from_secs(5);
const RECONNECT_POLL_SLICE: Duration = Duration::from_millis(50);

#[derive(Clone, Debug)]
pub struct BridgeConfig {
    pub socket_path: PathBuf,
    pub project_path: Option<PathBuf>,
    pub project_id: Option<String>,
    pub daemon_bin: Option<PathBuf>,
    pub policy: DataDisclosurePolicy,
    pub shutdown_daemon_on_exit: bool,
}

/// Returns `Ok(Some(child))` if this call spawned `meditord`, or `Ok(None)` if it was already running.
pub fn ensure_daemon_running(config: &BridgeConfig) -> Result<Option<Child>> {
    ensure_transport_supported()?;
    if call_rpc(&config.socket_path, "daemon.ping", json!({})).is_ok() {
        return Ok(None);
    }

    let project_path = config.project_path.as_ref().context(
        "meditord が未起動のため自動起動するには --project <path.json> または MEDITOR_PROJECT が必要です",
    )?;
    let daemon_bin = resolve_daemon_bin(config.daemon_bin.as_deref());

    let mut cmd = Command::new(&daemon_bin);
    cmd.arg("--socket")
        .arg(&config.socket_path)
        .arg("--project")
        .arg(project_path);
    if let Some(id) = &config.project_id {
        cmd.arg("--project-id").arg(id);
    }
    if !config.policy.allow_video_frames {
        cmd.arg("--deny-video-frames");
    }
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    let mut child = cmd
        .spawn()
        .with_context(|| format!("meditord を自動起動できません ({})", daemon_bin.display()))?;

    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if call_rpc(&config.socket_path, "daemon.ping", json!({})).is_ok() {
            return Ok(Some(child));
        }
        if let Some(status) = child.try_wait()? {
            bail!("自動起動した meditord が初期化前に終了しました ({status})");
        }
        thread::sleep(Duration::from_millis(50));
    }

    let _ = child.kill();
    let _ = child.wait();
    bail!(
        "meditord の起動待機がタイムアウトしました ({})",
        config.socket_path.display()
    )
}

fn resolve_daemon_bin(explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Some(env_bin) = env::var_os("MEDITOR_DAEMON_BIN")
        && !env_bin.is_empty()
    {
        return PathBuf::from(env_bin);
    }
    if let Ok(exe) = env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(format!("meditord{}", env::consts::EXE_SUFFIX));
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from(format!("meditord{}", env::consts::EXE_SUFFIX))
}

pub fn serve_stdio<R: BufRead, W: Write + Send + 'static>(
    config: &BridgeConfig,
    reader: R,
    writer: W,
) -> Result<()> {
    let mut spawned_child = ensure_daemon_running(config)?;
    let shared_writer = Arc::new(Mutex::new(writer));
    let stop_flag = Arc::new(AtomicBool::new(false));
    let mut subscriber_thread: Option<thread::JoinHandle<()>> = None;

    for line_result in reader.lines() {
        let line = line_result?;
        if line.trim().is_empty() {
            continue;
        }
        let parsed = serde_json::from_str::<RpcRequest>(&line);
        let is_valid_initialize = matches!(
            &parsed,
            Ok(req)
                if req.id.is_some()
                    && req.jsonrpc == JSONRPC_VERSION
                    && req.method == "initialize"
        );
        let response = match parsed {
            Ok(req) => handle_mcp_request(config, req),
            Err(err) => Some(RpcResponse::err(
                Value::Null,
                PARSE_ERROR,
                format!("JSON 解析エラー: {err}"),
                None,
            )),
        };

        let initial_reader = if is_valid_initialize && subscriber_thread.is_none() {
            match subscribe_to_daemon(&config.socket_path) {
                Ok(reader) => Some(reader),
                Err(err) => {
                    eprintln!(
                        "meditor-mcp: 注釈通知の購読開始に失敗しました（再接続を継続します）: {err:#}"
                    );
                    None
                }
            }
        } else {
            None
        };

        if let Some(resp) = response {
            let encoded = serde_json::to_string(&resp)?;
            write_json_line(&shared_writer, &stop_flag, &encoded)?;
        }

        if is_valid_initialize && subscriber_thread.is_none() {
            let socket_path = config.socket_path.clone();
            let writer_clone = Arc::clone(&shared_writer);
            let stop_clone = Arc::clone(&stop_flag);
            subscriber_thread = Some(thread::spawn(move || {
                run_notification_subscriber(socket_path, initial_reader, writer_clone, stop_clone);
            }));
        }
    }

    {
        let mut guard = shared_writer
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        stop_flag.store(true, Ordering::SeqCst);
        let _ = guard.flush();
    }

    if config.shutdown_daemon_on_exit
        && let Some(mut child) = spawned_child.take()
    {
        let _ = call_rpc(&config.socket_path, "daemon.shutdown", json!({}));
        let _ = child.wait();
        if let Some(handle) = subscriber_thread.take() {
            let _ = handle.join();
        }
    }
    Ok(())
}

fn write_json_line<W: Write>(
    shared_writer: &Mutex<W>,
    stop_flag: &AtomicBool,
    line: &str,
) -> Result<bool> {
    let mut guard = shared_writer
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if stop_flag.load(Ordering::SeqCst) {
        return Ok(false);
    }
    let mut encoded = String::with_capacity(line.len() + 1);
    encoded.push_str(line);
    encoded.push('\n');
    guard.write_all(encoded.as_bytes())?;
    guard.flush()?;
    Ok(true)
}

fn subscribe_to_daemon(socket_path: &Path) -> Result<RpcReader> {
    let mut stream = RpcStream::connect(socket_path)?;
    let resp = stream.call(SUBSCRIBE_ANNOTATION_REQUESTS_RPC, json!({}))?;
    if let Some(err) = resp.error {
        bail!(
            "{} failed ({}): {}",
            SUBSCRIBE_ANNOTATION_REQUESTS_RPC,
            err.code,
            err.message
        );
    }
    let subscribed = resp
        .result
        .as_ref()
        .and_then(|res| res.get("subscribed"))
        .and_then(Value::as_bool)
        .unwrap_or(false);
    if !subscribed {
        bail!(
            "{} did not acknowledge subscription",
            SUBSCRIBE_ANNOTATION_REQUESTS_RPC
        );
    }
    let (reader, _writer) = stream.into_split();
    Ok(reader)
}

fn run_notification_subscriber<W: Write + Send + 'static>(
    socket_path: PathBuf,
    mut initial_reader: Option<RpcReader>,
    shared_writer: Arc<Mutex<W>>,
    stop_flag: Arc<AtomicBool>,
) {
    let mut backoff = INITIAL_RECONNECT_BACKOFF;

    while !stop_flag.load(Ordering::SeqCst) {
        let mut reader = match initial_reader.take() {
            Some(reader) => {
                backoff = INITIAL_RECONNECT_BACKOFF;
                reader
            }
            None => match subscribe_to_daemon(&socket_path) {
                Ok(reader) => {
                    backoff = INITIAL_RECONNECT_BACKOFF;
                    reader
                }
                Err(err) => {
                    if stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    eprintln!(
                        "meditor-mcp: 注釈通知の再接続に失敗しました（{}ms 後に再試行）: {err:#}",
                        backoff.as_millis()
                    );
                    if !sleep_with_stop(backoff, &stop_flag) {
                        break;
                    }
                    backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
                    continue;
                }
            },
        };

        loop {
            match reader.read_line() {
                Ok(Some(line)) => {
                    if line.trim().is_empty() {
                        continue;
                    }
                    let Some(encoded) = parse_forwardable_notification(&line) else {
                        continue;
                    };
                    match write_json_line(&shared_writer, &stop_flag, &encoded) {
                        Ok(true) => {}
                        Ok(false) => return,
                        Err(err) => {
                            if !stop_flag.load(Ordering::SeqCst) {
                                eprintln!(
                                    "meditor-mcp: stdout への注釈通知転送に失敗しました: {err:#}"
                                );
                            }
                            return;
                        }
                    }
                }
                Ok(None) => {
                    if stop_flag.load(Ordering::SeqCst) {
                        return;
                    }
                    eprintln!(
                        "meditor-mcp: 注釈通知ストリームが切断されました（{}ms 後に再接続）",
                        backoff.as_millis()
                    );
                    break;
                }
                Err(err) => {
                    if stop_flag.load(Ordering::SeqCst) {
                        return;
                    }
                    eprintln!(
                        "meditor-mcp: 注釈通知ストリームの読込に失敗しました（{}ms 後に再接続）: {err:#}",
                        backoff.as_millis()
                    );
                    break;
                }
            }
        }

        if !sleep_with_stop(backoff, &stop_flag) {
            break;
        }
        backoff = (backoff * 2).min(MAX_RECONNECT_BACKOFF);
    }
}

fn sleep_with_stop(duration: Duration, stop_flag: &AtomicBool) -> bool {
    let deadline = Instant::now() + duration;
    while Instant::now() < deadline {
        if stop_flag.load(Ordering::SeqCst) {
            return false;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        thread::sleep(remaining.min(RECONNECT_POLL_SLICE));
    }
    !stop_flag.load(Ordering::SeqCst)
}

fn parse_forwardable_notification(line: &str) -> Option<String> {
    let value: Value = serde_json::from_str(line).ok()?;
    if value.get("jsonrpc").and_then(Value::as_str) != Some(JSONRPC_VERSION) {
        return None;
    }
    if value.get("id").is_some() {
        return None;
    }
    if value.get("method").and_then(Value::as_str) != Some(ANNOTATION_REQUEST_NOTIFICATION_METHOD) {
        return None;
    }
    let params = value.get("params")?;
    if !params.is_object() {
        return None;
    }
    serde_json::to_string(&json!({
        "jsonrpc": JSONRPC_VERSION,
        "method": ANNOTATION_REQUEST_NOTIFICATION_METHOD,
        "params": params,
    }))
    .ok()
}

fn handle_mcp_request(config: &BridgeConfig, req: RpcRequest) -> Option<RpcResponse> {
    // JSON-RPC notifications (no `id`) never receive a response.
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
        "initialize" => {
            let requested_version = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_PROTOCOL_VERSION);
            let negotiated = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested_version) {
                requested_version
            } else {
                DEFAULT_PROTOCOL_VERSION
            };
            Some(RpcResponse::ok(
                id,
                json!({
                    "protocolVersion": negotiated,
                    "capabilities": {
                        "tools": {
                            "listChanged": false
                        },
                        "experimental": {
                            "meditor": {
                                "annotationRequestNotification": ANNOTATION_REQUEST_NOTIFICATION_METHOD
                            }
                        }
                    },
                    "serverInfo": {
                        "name": "meditor-mcp",
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ))
        }
        "ping" => Some(RpcResponse::ok(id, json!({}))),
        "tools/list" => forward_to_daemon(id, &config.socket_path, "mcp.tools.list", json!({})),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return Some(RpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    "tools/call には name が必須です",
                    None,
                ));
            };
            if !McpProposalService::exposed_tools().contains(&name) {
                return Some(RpcResponse::err(
                    id,
                    INVALID_PARAMS,
                    format!("未公開または存在しない MCP ツールです: {name}"),
                    None,
                ));
            }
            if let Some(denied) = check_local_policy(config.policy, name) {
                return Some(RpcResponse::ok(
                    id,
                    serde_json::to_value(denied).expect("denied output serializes"),
                ));
            }
            let arguments = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            forward_to_daemon(
                id,
                &config.socket_path,
                "mcp.tools.call",
                json!({
                    "name": name,
                    "arguments": arguments,
                }),
            )
        }
        other => Some(RpcResponse::err(
            id,
            METHOD_NOT_FOUND,
            format!("未対応の MCP メソッドです: {other}"),
            None,
        )),
    }
}

fn check_local_policy(policy: DataDisclosurePolicy, tool_name: &str) -> Option<ToolCallOutput> {
    if !policy.allow_video_frames
        && matches!(tool_name, "inspect_video_frame" | "compare_proposal_frames")
    {
        return Some(ToolCallOutput::err_json(ToolError::new(
            "POLICY_DENIED",
            "プロジェクトのデータ開示ポリシーにより映像フレーム画像の外部開示が許可されていません。",
        )));
    }
    if !policy.allow_audio_metrics
        && matches!(
            tool_name,
            "measure_audio_loudness" | "analyze_waveform_and_speech"
        )
    {
        return Some(ToolCallOutput::err_json(ToolError::new(
            "POLICY_DENIED",
            "データ開示ポリシーにより音声計測値の外部開示が禁止されています。",
        )));
    }
    if !policy.allow_transcription && tool_name == "read_transcription" {
        return Some(ToolCallOutput::err_json(ToolError::new(
            "POLICY_DENIED",
            "データ開示ポリシーにより文字起こし結果の外部開示が禁止されています。",
        )));
    }
    None
}

fn forward_to_daemon(
    id: Value,
    socket_path: &Path,
    method: &str,
    params: Value,
) -> Option<RpcResponse> {
    match call_rpc(socket_path, method, params) {
        Ok(resp) => {
            if let Some(err) = resp.error {
                Some(RpcResponse::err(id, err.code, err.message, err.data))
            } else {
                Some(RpcResponse::ok(
                    id,
                    resp.result.unwrap_or_else(|| json!({})),
                ))
            }
        }
        Err(err) => Some(RpcResponse::err(
            id,
            INTERNAL_ERROR,
            format!("meditord との通信に失敗しました: {err:#}"),
            None,
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwardable_notification_accepts_annotation_request_without_id() {
        let valid = json!({
            "jsonrpc": "2.0",
            "method": ANNOTATION_REQUEST_NOTIFICATION_METHOD,
            "params": {
                "event_kind": "annotation_added",
                "annotation_id": "ann_001"
            }
        })
        .to_string();
        let forwarded = parse_forwardable_notification(&valid).expect("valid notification");
        let parsed: Value = serde_json::from_str(&forwarded).unwrap();
        assert_eq!(parsed["jsonrpc"], "2.0");
        assert!(parsed.get("id").is_none());
        assert_eq!(parsed["method"], ANNOTATION_REQUEST_NOTIFICATION_METHOD);
        assert_eq!(parsed["params"]["annotation_id"], "ann_001");
    }

    #[test]
    fn forwardable_notification_rejects_id_and_unknown_methods() {
        let with_id = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": ANNOTATION_REQUEST_NOTIFICATION_METHOD,
            "params": {}
        })
        .to_string();
        assert!(parse_forwardable_notification(&with_id).is_none());

        let wrong_method = json!({
            "jsonrpc": "2.0",
            "method": "notifications/other",
            "params": {}
        })
        .to_string();
        assert!(parse_forwardable_notification(&wrong_method).is_none());
    }
}
