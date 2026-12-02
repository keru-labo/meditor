//! `meditor-mcp` stdio MCP bridge binary entrypoint.

#![forbid(unsafe_code)]

use anyhow::{Context, Result, bail};
use meditor_core::proposal::DataDisclosurePolicy;
use meditor_mcp::{BridgeConfig, serve_stdio};
use meditord::rpc::resolve_socket_path;
use std::{
    env,
    io::{self, BufReader},
    path::PathBuf,
};

fn main() -> Result<()> {
    let mut socket_override: Option<PathBuf> = None;
    let mut project_path: Option<PathBuf> = env::var_os("MEDITOR_PROJECT")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let mut project_id: Option<String> = env::var("MEDITOR_PROJECT_ID")
        .ok()
        .filter(|v| !v.is_empty());
    let mut daemon_bin: Option<PathBuf> = None;
    let mut policy = DataDisclosurePolicy::default();
    if env::var("MEDITOR_ALLOW_VIDEO_FRAMES").ok().as_deref() == Some("0") {
        policy.allow_video_frames = false;
    }
    let mut shutdown_daemon_on_exit = false;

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
            "--meditord" => {
                let value = args
                    .next()
                    .context("--meditord には実行ファイルパスが必要です")?;
                daemon_bin = Some(PathBuf::from(value));
            }
            "--deny-video-frames" => {
                policy.allow_video_frames = false;
            }
            "--shutdown-daemon-on-exit" => {
                shutdown_daemon_on_exit = true;
            }
            "--help" | "-h" => {
                eprintln!(
                    "Usage: meditor-mcp [--project <path.json>] [--project-id <id>] [--socket <path>] [--meditord <bin>] [--deny-video-frames] [--shutdown-daemon-on-exit]"
                );
                return Ok(());
            }
            other => bail!("不明な引数です: {other}"),
        }
    }

    let config = BridgeConfig {
        socket_path: resolve_socket_path(socket_override.as_deref()),
        project_path,
        project_id,
        daemon_bin,
        policy,
        shutdown_daemon_on_exit,
    };

    let stdin = io::stdin();
    let stdout = io::stdout();
    serve_stdio(&config, BufReader::new(stdin.lock()), stdout.lock())
}
