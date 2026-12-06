//! Newline-delimited JSON-RPC 2.0 protocol helpers and local IPC transport
//! over Unix domain sockets and Windows Named Pipes.

#[cfg(any(unix, windows))]
use anyhow::Context;
use anyhow::Result;
#[cfg(windows)]
use anyhow::anyhow;
#[cfg(not(unix))]
use anyhow::bail;
#[cfg(windows)]
use interprocess::{
    ConnectWaitMode,
    os::windows::{
        ToWtf16,
        named_pipe::{
            DuplexPipeStream, PipeListener, PipeListenerOptions, RecvPipeStream, SendPipeStream,
            pipe_mode,
        },
        security_descriptor::SecurityDescriptor,
    },
};
use meditor_core::sha256::sha256_prefixed;
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(any(unix, windows))]
use std::io::{BufRead, BufReader, Write};
use std::{
    env,
    path::{Path, PathBuf},
};
#[cfg(unix)]
use std::{
    fs,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
};
#[cfg(windows)]
use std::{io, time::Duration};

pub const UNSUPPORTED_TRANSPORT_ERROR: &str =
    "local IPC transport is supported only on Unix (domain socket) and Windows (Named Pipe)";

pub const WINDOWS_PIPE_PREFIX: &str = r"\\.\pipe\";
pub const MAX_WINDOWS_PIPE_NAME_LEN: usize = 256;

#[cfg(windows)]
const OWNER_ONLY_SDDL: &str = "D:P(A;;GA;;;OW)";
#[cfg(windows)]
const PIPE_BUFFER_SIZE_HINT: u32 = 65_536;
#[cfg(windows)]
const PIPE_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const PIPE_WAKE_TIMEOUT: Duration = Duration::from_millis(200);

pub fn ensure_transport_supported() -> Result<()> {
    #[cfg(any(unix, windows))]
    {
        Ok(())
    }
    #[cfg(not(any(unix, windows)))]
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

/// JSON-RPC 2.0 notification (intentionally omits `id`).
#[derive(Clone, Debug, PartialEq, Deserialize, Serialize)]
pub struct RpcNotification {
    pub jsonrpc: String,
    pub method: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub params: Option<Value>,
}

impl RpcNotification {
    pub fn new(method: impl Into<String>, params: Value) -> Self {
        Self {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            method: method.into(),
            params: Some(params),
        }
    }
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

/// Deterministically derives a Windows Named Pipe path (`\\.\pipe\meditor-...`) from
/// the resolved endpoint path. Always fits well within Windows's 256-character pipe name limit.
pub fn resolve_pipe_name(socket_path: &Path) -> String {
    let raw = socket_path.to_string_lossy();
    let digest = sha256_prefixed(raw.as_bytes());
    let hex = digest.strip_prefix("sha256:").unwrap_or(&digest);
    let short_hash = &hex[..32.min(hex.len())];

    let stem: String = socket_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("meditor")
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_') {
                c.to_ascii_lowercase()
            } else {
                '_'
            }
        })
        .take(32)
        .collect();
    let stem = stem.trim_matches('_');
    let label = if stem.is_empty() { "meditor" } else { stem };

    format!("{WINDOWS_PIPE_PREFIX}meditor-{label}-{short_hash}")
}

/// Read half of a persistent newline-delimited JSON-RPC connection.
pub struct RpcReader {
    #[cfg(unix)]
    inner: BufReader<UnixStream>,
    #[cfg(windows)]
    inner: BufReader<RecvPipeStream<pipe_mode::Bytes>>,
}

impl RpcReader {
    /// Reads the next newline-delimited frame. Returns `Ok(None)` on clean EOF.
    pub fn read_line(&mut self) -> Result<Option<String>> {
        #[cfg(any(unix, windows))]
        {
            let mut line = String::new();
            let bytes = self.inner.read_line(&mut line)?;
            if bytes == 0 {
                return Ok(None);
            }
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            Ok(Some(line))
        }
        #[cfg(not(any(unix, windows)))]
        {
            bail!(UNSUPPORTED_TRANSPORT_ERROR)
        }
    }
}

/// Write half of a persistent newline-delimited JSON-RPC connection.
pub struct RpcWriter {
    #[cfg(unix)]
    inner: UnixStream,
    #[cfg(windows)]
    inner: SendPipeStream<pipe_mode::Bytes>,
}

impl RpcWriter {
    /// Writes a single newline-delimited JSON-RPC line to the peer.
    pub fn write_line(&mut self, line: &str) -> Result<()> {
        #[cfg(unix)]
        {
            let mut payload = String::with_capacity(line.len() + 1);
            payload.push_str(line);
            payload.push('\n');
            self.inner.write_all(payload.as_bytes())?;
            self.inner.flush()?;
            Ok(())
        }
        #[cfg(windows)]
        {
            let mut payload = String::with_capacity(line.len() + 1);
            payload.push_str(line);
            payload.push('\n');
            // Named pipe writes go directly to the kernel pipe buffer without a userspace
            // BufWriter; skip FlushFileBuffers so push/pipelined writes do not block waiting
            // for the peer to drain before returning.
            self.inner.write_all(payload.as_bytes())?;
            Ok(())
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = line;
            bail!(UNSUPPORTED_TRANSPORT_ERROR)
        }
    }
}

/// Persistent bidirectional newline-delimited JSON-RPC stream over Unix socket or Windows Named Pipe.
pub struct RpcStream {
    reader: RpcReader,
    writer: RpcWriter,
}

impl RpcStream {
    pub fn connect(endpoint: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            let stream = UnixStream::connect(endpoint).with_context(|| {
                format!("meditord ソケットへ接続できません ({})", endpoint.display())
            })?;
            Self::from_unix(stream)
        }
        #[cfg(windows)]
        {
            let pipe_name = resolve_pipe_name(endpoint);
            let stream = DuplexPipeStream::<pipe_mode::Bytes>::connect_by_path_with_wait_mode(
                pipe_name.as_str(),
                ConnectWaitMode::Timeout(PIPE_CONNECT_TIMEOUT),
            )
            .with_context(|| {
                format!(
                    "meditord Named Pipe へ接続できません ({pipe_name}, endpoint={})",
                    endpoint.display()
                )
            })?;
            Ok(Self::from_windows_pipe(stream))
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = endpoint;
            bail!(UNSUPPORTED_TRANSPORT_ERROR)
        }
    }

    #[cfg(unix)]
    pub(crate) fn from_unix(stream: UnixStream) -> Result<Self> {
        let writer = stream.try_clone()?;
        Ok(Self {
            reader: RpcReader {
                inner: BufReader::new(stream),
            },
            writer: RpcWriter { inner: writer },
        })
    }

    #[cfg(windows)]
    pub(crate) fn from_windows_pipe(stream: DuplexPipeStream<pipe_mode::Bytes>) -> Self {
        let (recv, send) = stream.split();
        Self {
            reader: RpcReader {
                inner: BufReader::new(recv),
            },
            writer: RpcWriter { inner: send },
        }
    }

    pub fn write_line(&mut self, line: &str) -> Result<()> {
        self.writer.write_line(line)
    }

    pub fn read_line(&mut self) -> Result<Option<String>> {
        self.reader.read_line()
    }

    pub fn call(&mut self, method: &str, params: Value) -> Result<RpcResponse> {
        let request = RpcRequest {
            jsonrpc: JSONRPC_VERSION.to_owned(),
            id: Some(Value::Number(1.into())),
            method: method.to_owned(),
            params: Some(params),
        };
        let encoded = serde_json::to_string(&request)?;
        self.write_line(&encoded)?;

        let Some(line) = self.read_line()? else {
            anyhow::bail!("meditord が応答せずに接続を閉じました");
        };
        let response: RpcResponse =
            serde_json::from_str(&line).context("meditord からの JSON-RPC 応答を解析できません")?;
        Ok(response)
    }

    pub fn into_split(self) -> (RpcReader, RpcWriter) {
        (self.reader, self.writer)
    }
}

pub fn call_rpc(endpoint: &Path, method: &str, params: Value) -> Result<RpcResponse> {
    let mut stream = RpcStream::connect(endpoint)?;
    stream.call(method, params)
}

#[cfg(unix)]
pub fn call_unix_rpc(socket_path: &Path, method: &str, params: Value) -> Result<RpcResponse> {
    call_rpc(socket_path, method, params)
}

#[cfg(any(unix, windows))]
pub(crate) struct RpcListener {
    #[cfg(unix)]
    inner: UnixListener,
    #[cfg(windows)]
    inner: PipeListener<pipe_mode::Bytes, pipe_mode::Bytes>,
}

#[cfg(any(unix, windows))]
impl RpcListener {
    pub(crate) fn bind(endpoint: &Path) -> Result<Self> {
        #[cfg(unix)]
        {
            if let Some(parent) = endpoint.parent()
                && !parent.as_os_str().is_empty()
            {
                fs::create_dir_all(parent)?;
            }
            if endpoint.exists() {
                if UnixStream::connect(endpoint).is_ok() {
                    anyhow::bail!(
                        "別の meditord インスタンスが既に稼働しています ({})",
                        endpoint.display()
                    );
                }
                fs::remove_file(endpoint).with_context(|| {
                    format!(
                        "古いソケットファイルを削除できません ({})",
                        endpoint.display()
                    )
                })?;
            }
            let listener = UnixListener::bind(endpoint).with_context(|| {
                format!("Unix ソケットをバインドできません ({})", endpoint.display())
            })?;
            fs::set_permissions(endpoint, fs::Permissions::from_mode(0o600))?;
            Ok(Self { inner: listener })
        }
        #[cfg(windows)]
        {
            let pipe_name = resolve_pipe_name(endpoint);
            let sddl = OWNER_ONLY_SDDL
                .to_wtf_16()
                .map_err(|err| anyhow!("Named Pipe の SDDL 変換に失敗しました: {err}"))?;
            let security_descriptor = SecurityDescriptor::deserialize(&sddl)
                .context("Named Pipe のセキュリティ記述子を生成できません")?;
            let options = PipeListenerOptions::new()
                .path(pipe_name.as_str())
                .accept_remote(false)
                .input_buffer_size_hint(PIPE_BUFFER_SIZE_HINT)
                .output_buffer_size_hint(PIPE_BUFFER_SIZE_HINT)
                .security_descriptor(Some(security_descriptor));
            let listener = match options.create_duplex::<pipe_mode::Bytes>() {
                Ok(listener) => listener,
                Err(err) if err.kind() == io::ErrorKind::PermissionDenied => {
                    bail!(
                        "別の meditord インスタンスが既に稼働しているか、Named Pipe へのアクセス権がありません ({pipe_name}): {err}"
                    );
                }
                Err(err) => {
                    return Err(err).with_context(|| {
                        format!("Windows Named Pipe を作成できません ({pipe_name})")
                    });
                }
            };
            Ok(Self { inner: listener })
        }
    }

    pub(crate) fn accept(&self) -> Result<RpcStream> {
        #[cfg(unix)]
        {
            let (stream, _) = self.inner.accept()?;
            RpcStream::from_unix(stream)
        }
        #[cfg(windows)]
        {
            let stream = self.inner.accept()?;
            Ok(RpcStream::from_windows_pipe(stream))
        }
    }

    pub(crate) fn wake(endpoint: &Path) {
        #[cfg(unix)]
        {
            let _ = UnixStream::connect(endpoint);
        }
        #[cfg(windows)]
        {
            let pipe_name = resolve_pipe_name(endpoint);
            let _ = DuplexPipeStream::<pipe_mode::Bytes>::connect_by_path_with_wait_mode(
                pipe_name.as_str(),
                ConnectWaitMode::Timeout(PIPE_WAKE_TIMEOUT),
            );
        }
    }

    pub(crate) fn cleanup(endpoint: &Path) {
        #[cfg(unix)]
        {
            let _ = fs::remove_file(endpoint);
        }
        #[cfg(windows)]
        {
            let _ = endpoint;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn transport_is_supported_on_unix_and_windows() {
        #[cfg(any(unix, windows))]
        assert!(ensure_transport_supported().is_ok());
    }

    #[test]
    fn resolve_socket_path_prefers_explicit_path() {
        let explicit = PathBuf::from("/custom/meditor-explicit.sock");
        assert_eq!(resolve_socket_path(Some(&explicit)), explicit);
    }

    #[test]
    fn resolve_pipe_name_is_deterministic_and_distinct() {
        let path_a = Path::new("/tmp/project-a/meditor.sock");
        let path_b = Path::new("/tmp/project-b/meditor.sock");
        let win_upper = Path::new(r"C:\Users\Alice\meditor.sock");
        let win_lower = Path::new(r"C:\Users\alice\meditor.sock");

        let pipe_a_1 = resolve_pipe_name(path_a);
        let pipe_a_2 = resolve_pipe_name(path_a);
        let pipe_b = resolve_pipe_name(path_b);
        let pipe_upper = resolve_pipe_name(win_upper);
        let pipe_lower = resolve_pipe_name(win_lower);

        assert_eq!(pipe_a_1, pipe_a_2);
        assert_ne!(pipe_a_1, pipe_b);
        // Windows Named Pipe names are case-insensitive; hash guarantees distinctness even after lowercasing.
        assert_ne!(
            pipe_upper.to_ascii_lowercase(),
            pipe_lower.to_ascii_lowercase()
        );

        for pipe in [&pipe_a_1, &pipe_b, &pipe_upper, &pipe_lower] {
            assert!(
                pipe.starts_with(WINDOWS_PIPE_PREFIX),
                "missing pipe prefix: {pipe}"
            );
            assert!(
                pipe.len() <= MAX_WINDOWS_PIPE_NAME_LEN,
                "pipe name exceeds Windows 256-char limit ({}): {pipe}",
                pipe.len()
            );
            let suffix = &pipe[WINDOWS_PIPE_PREFIX.len()..];
            assert!(
                !suffix.contains('\\'),
                "pipe name suffix must not contain backslashes: {pipe}"
            );
        }
    }

    #[test]
    fn resolve_pipe_name_stays_within_length_limit_for_very_long_and_unicode_paths() {
        let long_segment = "a".repeat(400);
        let long_path = PathBuf::from(format!("/tmp/{long_segment}/日本語_プロジェクト.sock"));
        let long_path_other =
            PathBuf::from(format!("/tmp/{long_segment}/日本語_プロジェクト2.sock"));

        let pipe_1 = resolve_pipe_name(&long_path);
        let pipe_2 = resolve_pipe_name(&long_path_other);

        assert_ne!(pipe_1, pipe_2);
        assert!(pipe_1.starts_with(WINDOWS_PIPE_PREFIX));
        assert!(pipe_1.len() <= MAX_WINDOWS_PIPE_NAME_LEN);
        assert!(pipe_2.len() <= MAX_WINDOWS_PIPE_NAME_LEN);
        assert!(!pipe_1[WINDOWS_PIPE_PREFIX.len()..].contains('\\'));
    }
}
