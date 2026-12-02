//! `meditor-mcp` — thin stdio MCP bridge connecting external AI agents to `meditord`.
//!
//! Speaks newline-delimited JSON-RPC 2.0 over stdin/stdout implementing the MCP
//! `2025-03-26` protocol surface (`initialize`, `notifications/initialized`, `ping`,
//! `tools/list`, `tools/call`). Connects to a running `meditord` Unix domain socket
//! and transparently auto-spawns a headless `meditord` when none is running.
//!
//! # Authority boundary
//!
//! `meditor-mcp` forwards only the read-only, staging, and verification tools in
//! [`McpProposalService::EXPOSED_TOOLS`]. Proposal acceptance (`accept`) is never
//! exposed and cannot be invoked through this bridge.

#![forbid(unsafe_code)]

#[cfg(unix)]
use anyhow::Context;
use anyhow::{Result, bail};
use meditor_core::proposal::{DataDisclosurePolicy, McpProposalService};
#[cfg(not(unix))]
use meditord::rpc::UNSUPPORTED_TRANSPORT_ERROR;
#[cfg(unix)]
use meditord::rpc::call_unix_rpc;
use meditord::{
    rpc::{
        INTERNAL_ERROR, INVALID_PARAMS, INVALID_REQUEST, JSONRPC_VERSION, METHOD_NOT_FOUND,
        PARSE_ERROR, RpcRequest, RpcResponse,
    },
    tools::{ToolCallOutput, ToolError},
};
use serde_json::{Value, json};
#[cfg(unix)]
use std::{
    env,
    process::{Command, Stdio},
    thread,
    time::{Duration, Instant},
};
use std::{
    io::{BufRead, Write},
    path::{Path, PathBuf},
    process::Child,
};

pub const DEFAULT_PROTOCOL_VERSION: &str = "2025-03-26";
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-03-26", "2025-06-18", "2024-11-05"];

#[derive(Clone, Debug)]
pub struct BridgeConfig {
    pub socket_path: PathBuf,
    pub project_path: Option<PathBuf>,
    pub project_id: Option<String>,
    pub daemon_bin: Option<PathBuf>,
    pub policy: DataDisclosurePolicy,
    pub shutdown_daemon_on_exit: bool,
}

/// Ensures `meditord` is reachable on `config.socket_path`, spawning it headless if needed.
/// Returns `Ok(Some(child))` when this process spawned the daemon, or `Ok(None)` when
/// connecting to an already-running daemon.
#[cfg(unix)]
pub fn ensure_daemon_running(config: &BridgeConfig) -> Result<Option<Child>> {
    if call_unix_rpc(&config.socket_path, "daemon.ping", json!({})).is_ok() {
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

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if call_unix_rpc(&config.socket_path, "daemon.ping", json!({})).is_ok() {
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

/// Fails fast on non-Unix platforms because Phase 1 transport is Unix-domain-socket only.
#[cfg(not(unix))]
pub fn ensure_daemon_running(_config: &BridgeConfig) -> Result<Option<Child>> {
    bail!(UNSUPPORTED_TRANSPORT_ERROR)
}

#[cfg(unix)]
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

/// Runs the newline-delimited MCP JSON-RPC 2.0 loop reading from `reader` and writing to `writer`.
pub fn serve_stdio<R: BufRead, W: Write>(
    config: &BridgeConfig,
    reader: R,
    mut writer: W,
) -> Result<()> {
    #[cfg(unix)]
    let mut spawned_child = ensure_daemon_running(config)?;
    #[cfg(not(unix))]
    let _ = ensure_daemon_running(config)?;

    for line_result in reader.lines() {
        let line = line_result?;
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<RpcRequest>(&line) {
            Ok(req) => handle_mcp_request(config, req),
            Err(err) => Some(RpcResponse::err(
                Value::Null,
                PARSE_ERROR,
                format!("JSON 解析エラー: {err}"),
                None,
            )),
        };
        if let Some(resp) = response {
            let mut encoded = serde_json::to_string(&resp)?;
            encoded.push('\n');
            writer.write_all(encoded.as_bytes())?;
            writer.flush()?;
        }
    }

    #[cfg(unix)]
    if config.shutdown_daemon_on_exit
        && let Some(mut child) = spawned_child.take()
    {
        let _ = call_unix_rpc(&config.socket_path, "daemon.shutdown", json!({}));
        let _ = child.wait();
    }
    Ok(())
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

#[cfg(unix)]
fn forward_to_daemon(
    id: Value,
    socket_path: &Path,
    method: &str,
    params: Value,
) -> Option<RpcResponse> {
    match call_unix_rpc(socket_path, method, params) {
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

#[cfg(not(unix))]
fn forward_to_daemon(
    id: Value,
    _socket_path: &Path,
    _method: &str,
    _params: Value,
) -> Option<RpcResponse> {
    Some(RpcResponse::err(
        id,
        INTERNAL_ERROR,
        UNSUPPORTED_TRANSPORT_ERROR,
        None,
    ))
}
