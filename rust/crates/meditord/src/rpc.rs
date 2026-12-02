//! Newline-delimited JSON-RPC 2.0 protocol helpers for local IPC over Unix sockets.

#[cfg(unix)]
use anyhow::{Context, Result};
#[cfg(not(unix))]
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    env,
    path::{Path, PathBuf},
};
#[cfg(unix)]
use std::{
    io::{BufRead, BufReader, Write},
    os::unix::net::UnixStream,
};

/// Error returned on non-Unix platforms where Phase 1 Unix-domain-socket IPC is unavailable.
pub const UNSUPPORTED_TRANSPORT_ERROR: &str = "Phase 1 local IPC transport is Unix-domain-socket only; Windows Named Pipe support is future work";

/// Fails fast on non-Unix targets where Phase 1 local IPC transport is unsupported.
pub fn ensure_transport_supported() -> Result<()> {
    #[cfg(unix)]
    {
        Ok(())
    }
    #[cfg(not(unix))]
    {
        bail!(UNSUPPORTED_TRANSPORT_ERROR)
    }
}

pub const JSONRPC_VERSION: &str = "2.0";

pub const PARSE_ERROR: i64 = -32700;
pub const INVALID_REQUEST: i64 = -32600;
pub const METHOD_NOT_FOUND: i64 = -32601;
pub const INVALID_PARAMS: i64 = -32602;
pub const INTERNAL_ERROR: i64 = -32603;

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcRequest {
    pub jsonrpc: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<Value>,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct RpcResponse {
    pub jsonrpc: String,
    pub id: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub result: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<RpcError>,
}

impl RpcResponse {
    pub fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: Some(result),
            error: None,
        }
    }

    pub fn err(id: Value, code: i64, message: impl Into<String>, data: Option<Value>) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
                data,
            }),
        }
    }
}

/// Resolves the default Unix domain socket path for `meditord`.
/// Precedence: explicit override -> `MEDITOR_SOCKET` env -> `$XDG_RUNTIME_DIR/meditor.sock` -> temp fallback.
pub fn resolve_socket_path(explicit: Option<&Path>) -> PathBuf {
    if let Some(path) = explicit {
        return path.to_path_buf();
    }
    if let Some(env_path) = env::var_os("MEDITOR_SOCKET")
        && !env_path.is_empty()
    {
        return PathBuf::from(env_path);
    }
    #[cfg(unix)]
    if let Some(runtime_dir) = env::var_os("XDG_RUNTIME_DIR")
        && !runtime_dir.is_empty()
    {
        return PathBuf::from(runtime_dir).join("meditor.sock");
    }
    env::temp_dir().join("meditor.sock")
}

/// Sends a single newline-delimited JSON-RPC 2.0 request to `meditord` over a Unix socket.
#[cfg(unix)]
pub fn call_unix_rpc(socket_path: &Path, method: &str, params: Value) -> Result<RpcResponse> {
    let mut stream = UnixStream::connect(socket_path).with_context(|| {
        format!(
            "meditord ソケットへ接続できません ({})",
            socket_path.display()
        )
    })?;
    let request = RpcRequest {
        jsonrpc: JSONRPC_VERSION.to_owned(),
        id: Some(Value::Number(1.into())),
        method: method.to_owned(),
        params: Some(params),
    };
    let mut encoded = serde_json::to_string(&request)?;
    encoded.push('\n');
    stream.write_all(encoded.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut line = String::new();
    let bytes = reader.read_line(&mut line)?;
    if bytes == 0 {
        anyhow::bail!("meditord が応答せずに接続を閉じました");
    }
    let response: RpcResponse =
        serde_json::from_str(&line).context("meditord からの JSON-RPC 応答を解析できません")?;
    Ok(response)
}
