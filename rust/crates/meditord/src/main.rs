//! `meditord` binary entrypoint.

#![forbid(unsafe_code)]

use anyhow::{Context, Result, bail};
use meditor_core::proposal::DataDisclosurePolicy;
use meditord::{
    LoadedDaemonSession,
    rpc::{ensure_transport_supported, resolve_socket_path},
    run_daemon_blocking, validate_project_path,
};
use std::{env, path::PathBuf};

fn main() -> Result<()> {
    let mut socket_override: Option<PathBuf> = None;
    let mut project_path: Option<PathBuf> = env::var_os("MEDITOR_PROJECT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut project_id: Option<String> = env::var("MEDITOR_PROJECT_ID")
        .ok()
        .filter(|v| !v.is_empty());
    let mut policy = DataDisclosurePolicy::default();
    if env::var("MEDITOR_ALLOW_VIDEO_FRAMES").ok().as_deref() == Some("0") {
        policy.allow_video_frames = false;
    }

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                let value = args.next().context("--socket にはパスが必要です")?;
                socket_override = Some(PathBuf::from(value));
            }
            "--project" => {
                let value = args
                    .next()
                    .context("--project にはプロジェクト JSON パスが必要です")?;
                project_path = Some(PathBuf::from(value));
            }
            "--project-id" => {
                let value = args.next().context("--project-id には識別子が必要です")?;
                project_id = Some(value);
            }
            "--deny-video-frames" => {
                policy.allow_video_frames = false;
            }
            "--help" | "-h" => {
                eprintln!(
                    "Usage: meditord --project <path.json> [--project-id <id>] [--socket <path>] [--deny-video-frames]"
                );
                return Ok(());
            }
            other => bail!("不明な引数です: {other}"),
        }
    }

    ensure_transport_supported()?;
    let project_path = project_path
        .context("--project <path.json> または環境変数 MEDITOR_PROJECT を指定してください")?;
    validate_project_path(&project_path)?;
    let socket_path = resolve_socket_path(socket_override.as_deref());
    let state = LoadedDaemonSession::open(&project_path, project_id, policy)?;
    run_daemon_blocking(state, &socket_path)
}
