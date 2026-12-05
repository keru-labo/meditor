//! Typed JSON-RPC client and daemon auto-spawn helper for `meditor-ui`.

use crate::audio_out::PcmChunk;
use anyhow::{Context, Result, anyhow, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use meditor_core::{
    history::Edit,
    proposal::{
        AnnotationStatus, AnnotationTarget, ExportJobStatus, ProposalStatus,
        ResolvedExportSettings, VerificationStatus,
    },
};
use meditord::rpc::{
    RpcResponse, call_rpc, ensure_transport_supported, resolve_pipe_name, resolve_socket_path,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env,
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    thread,
    time::{Duration, Instant},
};

#[derive(Clone, Debug)]
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub project_path: Option<PathBuf>,
    pub project_id: Option<String>,
    pub daemon_bin: Option<PathBuf>,
    pub shutdown_daemon_on_exit: bool,
}

impl DaemonConfig {
    pub fn from_env_and_overrides(
        socket_override: Option<&Path>,
        project_override: Option<PathBuf>,
        project_id_override: Option<String>,
        daemon_bin: Option<PathBuf>,
        shutdown_daemon_on_exit: bool,
    ) -> Self {
        let project_path = project_override.or_else(|| {
            env::var_os("MEDITOR_PROJECT")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        });
        let project_id = project_id_override.or_else(|| {
            env::var("MEDITOR_PROJECT_ID")
                .ok()
                .filter(|v| !v.is_empty())
        });
        Self {
            socket_path: resolve_socket_path(socket_override),
            project_path,
            project_id,
            daemon_bin,
            shutdown_daemon_on_exit,
        }
    }
}

pub trait DaemonTransport {
    fn call(&self, method: &str, params: Value) -> Result<RpcResponse>;
}

#[derive(Clone, Debug)]
pub struct UnixDaemonTransport {
    #[cfg_attr(not(unix), allow(dead_code))]
    socket_path: PathBuf,
}

impl UnixDaemonTransport {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }
}

impl DaemonTransport for UnixDaemonTransport {
    #[cfg(unix)]
    fn call(&self, method: &str, params: Value) -> Result<RpcResponse> {
        call_rpc(&self.socket_path, method, params)
    }

    #[cfg(not(unix))]
    fn call(&self, _method: &str, _params: Value) -> Result<RpcResponse> {
        bail!("UnixDaemonTransport is only available on Unix platforms")
    }
}

#[derive(Clone, Debug)]
pub struct WindowsDaemonTransport {
    socket_path: PathBuf,
}

impl WindowsDaemonTransport {
    pub fn new(socket_path: PathBuf) -> Self {
        Self { socket_path }
    }

    pub fn pipe_name(&self) -> String {
        resolve_pipe_name(&self.socket_path)
    }
}

impl DaemonTransport for WindowsDaemonTransport {
    #[cfg(windows)]
    fn call(&self, method: &str, params: Value) -> Result<RpcResponse> {
        call_rpc(&self.socket_path, method, params)
    }

    #[cfg(not(windows))]
    fn call(&self, _method: &str, _params: Value) -> Result<RpcResponse> {
        bail!("WindowsDaemonTransport is only available on Windows")
    }
}

#[cfg(unix)]
pub type PlatformDaemonTransport = UnixDaemonTransport;
#[cfg(windows)]
pub type PlatformDaemonTransport = WindowsDaemonTransport;
#[cfg(not(any(unix, windows)))]
pub type PlatformDaemonTransport = UnixDaemonTransport;

pub fn default_daemon_transport(socket_path: PathBuf) -> PlatformDaemonTransport {
    PlatformDaemonTransport::new(socket_path)
}

/// Returns `Ok(Some(child))` if this call spawned `meditord`, or `Ok(None)` if it was already running.
pub fn ensure_daemon_running(config: &DaemonConfig) -> Result<Option<Child>> {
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

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TargetSpec {
    Committed,
    Proposal(String),
}

impl TargetSpec {
    pub fn to_json(&self) -> Value {
        match self {
            Self::Committed => json!({ "kind": "committed" }),
            Self::Proposal(id) => json!({ "kind": "proposal", "proposal_id": id }),
        }
    }
}

#[derive(Clone, Debug, Deserialize)]
pub struct VideoMetaDto {
    pub file: String,
    pub width: u32,
    pub height: u32,
    pub fps: f64,
    pub duration_us: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ClipMetaDto {
    pub clip_id: String,
    pub source_start_us: i64,
    pub source_end_us: i64,
    pub timeline_start_us: i64,
    pub timeline_end_us: i64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TrackMetaDto {
    pub track_id: String,
    pub index: usize,
    #[serde(default)]
    pub file: String,
    pub offset_us: i64,
    pub gain: f64,
    pub gain_db: f64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct PendingProposalSummaryDto {
    pub proposal_id: String,
    pub proposal_version: u32,
    pub status: ProposalStatus,
    pub base_revision: u64,
    pub summary: String,
    pub verified: bool,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ProjectStateDto {
    pub project_id: String,
    pub revision: u64,
    pub state_digest: String,
    pub source_duration_us: i64,
    pub timeline_duration_us: i64,
    pub video: VideoMetaDto,
    pub clip: ClipMetaDto,
    #[serde(default)]
    pub tracks: Vec<TrackMetaDto>,
    pub subtitle_count: usize,
    #[serde(default)]
    pub captions_use_source_time: bool,
    #[serde(default)]
    pub subtitle_style: Value,
    #[serde(default)]
    pub pending_proposals: Vec<PendingProposalSummaryDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SubtitleEntryDto {
    #[serde(default)]
    pub row: Option<usize>,
    pub id: String,
    pub speaker: String,
    pub text: String,
    pub start_us: i64,
    pub end_us: i64,
    pub source_start_us: i64,
    pub source_end_us: i64,
    #[serde(default)]
    pub style: Value,
}

#[derive(Clone, Debug, Deserialize)]
pub struct TimelineWindowDto {
    pub revision: u64,
    #[serde(default)]
    pub subtitles: Vec<SubtitleEntryDto>,
    #[serde(default)]
    pub next_cursor: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ActiveSubtitleDto {
    pub id: String,
    pub speaker: String,
    pub text: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct FrameObservationDto {
    pub requested_us: i64,
    pub actual_pts_us: i64,
    #[serde(default)]
    pub active_subtitles: Vec<ActiveSubtitleDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct FrameMetaDto {
    pub revision: u64,
    #[serde(default)]
    pub frames: Vec<FrameObservationDto>,
}

#[derive(Clone, Debug)]
pub struct FrameFetchDto {
    pub image_base64: String,
    pub mime_type: String,
    pub meta: FrameMetaDto,
}

#[derive(Clone, Debug, Deserialize)]
struct AudioWindowDto {
    sample_rate: u32,
    channels: u16,
    pcm_s16le_base64: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WaveformBinDto {
    pub offset_us: i64,
    pub rms_dbfs: f64,
    pub peak_dbfs: f64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct SubtitleAlignmentDto {
    pub subtitle_id: String,
    pub subtitle_start_us: i64,
    pub subtitle_end_us: i64,
    pub nearest_speech_onset_us: Option<i64>,
    pub nearest_speech_end_us: Option<i64>,
    pub onset_delta_us: Option<i64>,
    pub offset_delta_us: Option<i64>,
    #[serde(default)]
    pub note: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct WaveformAnalysisDto {
    pub revision: u64,
    pub track_id: String,
    pub range_us: [i64; 2],
    pub bin_ms: i64,
    #[serde(default)]
    pub bins: Vec<WaveformBinDto>,
    #[serde(default)]
    pub subtitle_alignment: Vec<SubtitleAlignmentDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ClippingSpanDto {
    pub start_us: i64,
    pub end_us: i64,
    pub max_dbtp: f64,
}

#[derive(Clone, Debug, Deserialize)]
pub struct LoudnessMetricsDto {
    pub integrated_lufs: f64,
    pub true_peak_dbtp: f64,
    #[serde(default)]
    pub sample_peak_dbfs: f64,
    #[serde(default)]
    pub noise_floor_dbfs: f64,
    #[serde(default)]
    pub clipping_spans: Vec<ClippingSpanDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct LoudnessResponseDto {
    pub revision: u64,
    pub range_us: [i64; 2],
    #[serde(default)]
    pub measurements: BTreeMap<String, LoudnessMetricsDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AnnotationEntryDto {
    pub annotation_id: String,
    pub base_revision: u64,
    pub status: AnnotationStatus,
    pub target_ref: AnnotationTarget,
    pub comment: String,
    #[serde(default)]
    pub attached_context: Value,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AnnotationsListDto {
    pub revision: u64,
    #[serde(default)]
    pub annotations: Vec<AnnotationEntryDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ProposalChangeDto {
    pub operation_index: usize,
    pub kind: String,
    pub target_label: String,
    pub target_timestamp_us: i64,
    pub before: String,
    pub after: String,
}

#[derive(Clone, Debug, Deserialize)]
pub struct EvidenceCheckDto {
    pub kind: String,
    pub status: VerificationStatus,
    pub detail: String,
    #[serde(default)]
    pub metrics: BTreeMap<String, f64>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ProposalEvidenceDto {
    pub evidence_id: String,
    pub overall_status: VerificationStatus,
    #[serde(default)]
    pub review_hotspots_us: Vec<i64>,
    #[serde(default)]
    pub results: Vec<EvidenceCheckDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ProposalDetailDto {
    pub proposal_id: String,
    pub proposal_version: u32,
    pub status: ProposalStatus,
    pub base_revision: u64,
    pub summary: String,
    #[serde(default)]
    pub rationale: String,
    #[serde(default)]
    pub review_note: Option<String>,
    #[serde(default)]
    pub focus_timestamps_us: Vec<i64>,
    #[serde(default)]
    pub annotation_ids: Vec<String>,
    #[serde(default)]
    pub reject_reason: Option<String>,
    #[serde(default)]
    pub committed_revision: Option<u64>,
    #[serde(default)]
    pub changes: Vec<ProposalChangeDto>,
    #[serde(default)]
    pub evidence: Option<ProposalEvidenceDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ProposalListDto {
    pub revision: u64,
    pub open_annotation_count: usize,
    #[serde(default)]
    pub proposals: Vec<ProposalDetailDto>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct CreatedAnnotationDto {
    pub annotation_id: String,
    pub base_revision: u64,
    pub status: AnnotationStatus,
}

#[derive(Clone, Debug, Deserialize)]
pub struct AcceptProposalDto {
    pub proposal_id: String,
    pub committed_revision: u64,
    pub state_digest: String,
    #[serde(default)]
    pub resolved_annotations: Vec<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct RejectProposalDto {
    pub proposal_id: String,
    pub status: ProposalStatus,
}

#[derive(Clone, Debug, Deserialize)]
pub struct DirectEditDto {
    pub changed: bool,
    #[serde(default)]
    pub revision: Option<u64>,
    #[serde(default)]
    pub state_digest: Option<String>,
    #[serde(default)]
    pub actor: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ExportJobDto {
    pub export_job_id: String,
    pub locked_revision: u64,
    #[serde(default)]
    pub locked_state_digest: String,
    pub status: ExportJobStatus,
    #[serde(default)]
    pub output_path: Option<String>,
    pub resolved_settings: ResolvedExportSettings,
    #[serde(default)]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
pub struct ExportJobListDto {
    pub revision: u64,
    #[serde(default)]
    pub export_jobs: Vec<ExportJobDto>,
}

pub struct DaemonClient<T: DaemonTransport> {
    transport: T,
}

impl<T: DaemonTransport> DaemonClient<T> {
    pub fn new(transport: T) -> Self {
        Self { transport }
    }

    fn call_rpc(&self, method: &str, params: Value) -> Result<Value> {
        let resp = self.transport.call(method, params)?;
        if let Some(err) = resp.error {
            let code = err
                .data
                .as_ref()
                .and_then(|d| d.get("code"))
                .and_then(Value::as_str);
            if let Some(code) = code {
                bail!("{code}: {}", err.message);
            }
            bail!("{}", err.message);
        }
        Ok(resp.result.unwrap_or_else(|| json!({})))
    }

    fn call_tool_raw(&self, name: &str, arguments: Value) -> Result<(Vec<Value>, bool)> {
        let result = self.call_rpc(
            "mcp.tools.call",
            json!({
                "name": name,
                "arguments": arguments,
            }),
        )?;
        let is_error = result
            .get("isError")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let content = result
            .get("content")
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        Ok((content, is_error))
    }

    fn call_tool_json(&self, name: &str, arguments: Value) -> Result<Value> {
        let (content, is_error) = self.call_tool_raw(name, arguments)?;
        let text = content
            .iter()
            .rev()
            .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|b| b.get("text").and_then(Value::as_str))
            .ok_or_else(|| anyhow!("{name} の応答にテキストブロックがありません"))?;
        let parsed: Value = serde_json::from_str(text)
            .map_err(|e| anyhow!("{name} の JSON 応答を解析できません: {e}"))?;
        if is_error {
            let code = parsed
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("TOOL_ERROR");
            let msg = parsed
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or(text);
            bail!("{code}: {msg}");
        }
        Ok(parsed)
    }

    pub fn inspect_project_state(&self) -> Result<ProjectStateDto> {
        let val = self.call_tool_json(
            "inspect_project_state",
            json!({
                "include_tracks": true,
                "include_pending_proposals": true,
            }),
        )?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn read_timeline_window(
        &self,
        target: &TargetSpec,
        range_us: [i64; 2],
    ) -> Result<TimelineWindowDto> {
        let mut all_subtitles = Vec::new();
        let mut cursor: Option<String> = None;
        let mut revision;

        loop {
            let mut args = json!({
                "target": target.to_json(),
                "range_us": range_us,
                "include": ["subtitles"],
                "limit": 200,
            });
            if let Some(c) = &cursor {
                args["cursor"] = json!(c);
            }
            let page: TimelineWindowDto =
                serde_json::from_value(self.call_tool_json("read_timeline_window", args)?)?;
            revision = page.revision;
            all_subtitles.extend(page.subtitles);
            match page.next_cursor {
                Some(next) if !next.is_empty() => cursor = Some(next),
                _ => break,
            }
        }

        Ok(TimelineWindowDto {
            revision,
            subtitles: all_subtitles,
            next_cursor: None,
        })
    }

    pub fn inspect_video_frame(
        &self,
        target: &TargetSpec,
        timestamp_us: i64,
        width: u32,
    ) -> Result<FrameFetchDto> {
        let (content, is_error) = self.call_tool_raw(
            "inspect_video_frame",
            json!({
                "target": target.to_json(),
                "time_basis": "timeline",
                "timestamps_us": [timestamp_us],
                "width": width,
                "format": "jpeg",
                "quality": 78,
                "render_subtitles": true,
                "layout": "single",
            }),
        )?;
        let text = content
            .iter()
            .rev()
            .find(|b| b.get("type").and_then(Value::as_str) == Some("text"))
            .and_then(|b| b.get("text").and_then(Value::as_str))
            .ok_or_else(|| anyhow!("inspect_video_frame の応答にメタデータがありません"))?;
        if is_error {
            let parsed: Value = serde_json::from_str(text).unwrap_or_else(|_| json!({}));
            let code = parsed
                .pointer("/error/code")
                .and_then(Value::as_str)
                .unwrap_or("FRAME_ERROR");
            let msg = parsed
                .pointer("/error/message")
                .and_then(Value::as_str)
                .unwrap_or(text);
            bail!("{code}: {msg}");
        }
        let image_block = content
            .iter()
            .find(|b| b.get("type").and_then(Value::as_str) == Some("image"))
            .ok_or_else(|| anyhow!("inspect_video_frame の応答に画像ブロックがありません"))?;
        let image_base64 = image_block
            .get("data")
            .and_then(Value::as_str)
            .ok_or_else(|| anyhow!("画像データが欠落しています"))?
            .to_owned();
        let mime_type = image_block
            .get("mimeType")
            .and_then(Value::as_str)
            .unwrap_or("image/jpeg")
            .to_owned();
        let meta: FrameMetaDto = serde_json::from_str(text)?;
        Ok(FrameFetchDto {
            image_base64,
            mime_type,
            meta,
        })
    }

    pub fn analyze_waveform_and_speech(
        &self,
        target: &TargetSpec,
        track_id: &str,
        range_us: [i64; 2],
        compare_subtitle_ids: &[String],
    ) -> Result<WaveformAnalysisDto> {
        let val = self.call_tool_json(
            "analyze_waveform_and_speech",
            json!({
                "target": target.to_json(),
                "time_basis": "timeline",
                "range_us": range_us,
                "track_id": track_id,
                "bin_ms": 50,
                "compare_subtitle_ids": compare_subtitle_ids,
            }),
        )?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn measure_audio_loudness(
        &self,
        target: &TargetSpec,
        scope: &[String],
        range_us: [i64; 2],
    ) -> Result<LoudnessResponseDto> {
        let val = self.call_tool_json(
            "measure_audio_loudness",
            json!({
                "target": target.to_json(),
                "time_basis": "timeline",
                "range_us": range_us,
                "scope": scope,
                "clipping_threshold_dbtp": -0.3,
            }),
        )?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn read_annotations(&self, only_open: bool) -> Result<AnnotationsListDto> {
        let status = if only_open { "open" } else { "all" };
        let val = self.call_tool_json("read_annotations", json!({ "status": status }))?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn list_proposals(&self, only_open: bool) -> Result<ProposalListDto> {
        let val = self.call_rpc("human.list_proposals", json!({ "only_open": only_open }))?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn add_annotation(
        &self,
        target: &AnnotationTarget,
        comment: &str,
        attached_context: Value,
    ) -> Result<CreatedAnnotationDto> {
        let val = self.call_rpc(
            "human.add_annotation",
            json!({
                "target": target,
                "comment": comment,
                "attached_context": attached_context,
            }),
        )?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn accept_proposal(&self, proposal_id: &str) -> Result<AcceptProposalDto> {
        let val = self.call_rpc(
            "human.accept_proposal",
            json!({ "proposal_id": proposal_id }),
        )?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn reject_proposal(&self, proposal_id: &str, reason: &str) -> Result<RejectProposalDto> {
        let val = self.call_rpc(
            "human.reject_proposal",
            json!({
                "proposal_id": proposal_id,
                "reason": reason,
            }),
        )?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn apply_direct_edit(&self, edit: &Edit) -> Result<DirectEditDto> {
        let val = self.call_rpc("human.apply_direct_edit", json!({ "edit": edit }))?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn list_export_jobs(&self) -> Result<ExportJobListDto> {
        let val = self.call_rpc("human.list_export_jobs", json!({}))?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn approve_export(
        &self,
        export_job_id: &str,
        output_path: Option<&str>,
    ) -> Result<ExportJobDto> {
        let mut params = json!({ "export_job_id": export_job_id });
        if let Some(path) = output_path {
            params["output_path"] = json!(path);
        }
        let val = self.call_rpc("human.approve_export", params)?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn reject_export(&self, export_job_id: &str, reason: &str) -> Result<ExportJobDto> {
        let val = self.call_rpc(
            "human.reject_export",
            json!({
                "export_job_id": export_job_id,
                "reason": reason,
            }),
        )?;
        Ok(serde_json::from_value(val)?)
    }

    pub fn render_audio_window(&self, start_us: i64, end_us: i64) -> Result<PcmChunk> {
        let val = self.call_rpc(
            "ui.render_audio_window",
            json!({ "start_us": start_us, "end_us": end_us }),
        )?;
        let dto: AudioWindowDto = serde_json::from_value(val)?;
        let bytes = BASE64.decode(&dto.pcm_s16le_base64)?;
        Ok(PcmChunk {
            sample_rate: dto.sample_rate,
            channels: dto.channels,
            samples: bytes
                .as_chunks::<2>()
                .0
                .iter()
                .map(|pair| i16::from_le_bytes(*pair))
                .collect(),
        })
    }

    pub fn shutdown(&self) -> Result<()> {
        let _ = self.call_rpc("daemon.shutdown", json!({}))?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    type MockHandler = Box<dyn FnMut(&str, Value) -> Result<RpcResponse>>;

    struct MockTransport {
        handler: RefCell<MockHandler>,
    }

    impl MockTransport {
        fn new(f: impl FnMut(&str, Value) -> Result<RpcResponse> + 'static) -> Self {
            Self {
                handler: RefCell::new(Box::new(f)),
            }
        }
    }

    impl DaemonTransport for MockTransport {
        fn call(&self, method: &str, params: Value) -> Result<RpcResponse> {
            (self.handler.borrow_mut())(method, params)
        }
    }

    #[test]
    fn client_surfaces_structured_rpc_error_codes() {
        let transport = MockTransport::new(|method, _| {
            assert_eq!(method, "human.accept_proposal");
            Ok(RpcResponse::err(
                json!(1),
                -32603,
                "参照した編集版が変更されています",
                Some(json!({ "code": "STALE_REFERENCE" })),
            ))
        });
        let client = DaemonClient::new(transport);
        let err = client.accept_proposal("prop_001").unwrap_err();
        assert!(err.to_string().contains("STALE_REFERENCE"));
    }

    #[test]
    fn client_paginates_read_timeline_window() {
        let mut calls = 0usize;
        let transport = MockTransport::new(move |method, params| {
            assert_eq!(method, "mcp.tools.call");
            assert_eq!(params["name"], "read_timeline_window");
            calls += 1;
            let page = if calls == 1 {
                json!({
                    "revision": 3,
                    "subtitles": [{
                        "row": 0, "id": "sub_01", "speaker": "A", "text": "hello",
                        "start_us": 0, "end_us": 1_000_000,
                        "source_start_us": 0, "source_end_us": 1_000_000
                    }],
                    "next_cursor": "1"
                })
            } else {
                assert_eq!(params["arguments"]["cursor"], "1");
                json!({
                    "revision": 3,
                    "subtitles": [{
                        "row": 1, "id": "sub_02", "speaker": "B", "text": "world",
                        "start_us": 1_000_000, "end_us": 2_000_000,
                        "source_start_us": 1_000_000, "source_end_us": 2_000_000
                    }],
                    "next_cursor": null
                })
            };
            Ok(RpcResponse::ok(
                json!(1),
                json!({
                    "isError": false,
                    "content": [{ "type": "text", "text": page.to_string() }]
                }),
            ))
        });
        let client = DaemonClient::new(transport);
        let window = client
            .read_timeline_window(&TargetSpec::Committed, [0, 2_000_000])
            .unwrap();
        assert_eq!(window.revision, 3);
        assert_eq!(window.subtitles.len(), 2);
        assert_eq!(window.subtitles[1].id, "sub_02");
    }

    #[test]
    fn preview_frames_are_requested_with_daemon_rendered_subtitles() {
        let transport = MockTransport::new(|method, params| {
            assert_eq!(method, "mcp.tools.call");
            assert_eq!(params["name"], "inspect_video_frame");
            assert_eq!(
                params["arguments"]["render_subtitles"], true,
                "the preview must not draw subtitles with its own rasterizer"
            );
            Ok(RpcResponse::ok(
                json!(1),
                json!({
                    "isError": false,
                    "content": [
                        { "type": "image", "mimeType": "image/jpeg", "data": "AAAA" },
                        { "type": "text", "text": json!({ "revision": 1, "frames": [] }).to_string() }
                    ]
                }),
            ))
        });
        let fetched = DaemonClient::new(transport)
            .inspect_video_frame(&TargetSpec::Committed, 0, 640)
            .unwrap();
        assert_eq!(fetched.meta.revision, 1);
    }

    #[test]
    fn windows_transport_derives_pipe_name_and_factory_constructs_platform_transport() {
        let endpoint = PathBuf::from("/tmp/meditor-ui-test.sock");
        let win_transport = WindowsDaemonTransport::new(endpoint.clone());
        assert_eq!(win_transport.pipe_name(), resolve_pipe_name(&endpoint));
        let _platform: PlatformDaemonTransport = default_daemon_transport(endpoint);
    }
}
