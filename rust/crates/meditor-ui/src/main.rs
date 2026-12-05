use anyhow::{Context, Result, bail, ensure};
use meditor_ui::{
    client::{DaemonClient, DaemonConfig, default_daemon_transport, ensure_daemon_running},
    controller::UiController,
    model::{AttachedContextView, ConnectionStatus, frame_duration_us},
    window::{CheckWindow, bind_callbacks, sync_window},
};
use slint::{
    ComponentHandle, PhysicalSize, Rgb8Pixel, Timer, TimerMode,
    platform::{
        Platform, PlatformError, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use std::{
    cell::RefCell,
    env,
    path::PathBuf,
    rc::Rc,
    time::{Duration, Instant},
};

struct LaunchOptions {
    config: DaemonConfig,
    smoke_project: Option<PathBuf>,
}

fn parse_args() -> Result<LaunchOptions> {
    let mut socket_override: Option<PathBuf> = None;
    let mut project_override: Option<PathBuf> = None;
    let mut project_id_override: Option<String> = None;
    let mut daemon_bin: Option<PathBuf> = None;
    let mut shutdown_daemon_on_exit = false;
    let mut smoke_project: Option<PathBuf> = None;

    let mut args = env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--socket" => {
                let val = args.next().context("--socket にはパスが必要です")?;
                socket_override = Some(PathBuf::from(val));
            }
            "--project" => {
                let val = args
                    .next()
                    .context("--project にはプロジェクト JSON パスが必要です")?;
                project_override = Some(PathBuf::from(val));
            }
            "--project-id" => {
                let val = args.next().context("--project-id には識別子が必要です")?;
                project_id_override = Some(val);
            }
            "--meditord" => {
                let val = args
                    .next()
                    .context("--meditord には実行ファイルパスが必要です")?;
                daemon_bin = Some(PathBuf::from(val));
            }
            "--shutdown-daemon-on-exit" => {
                shutdown_daemon_on_exit = true;
            }
            "--smoke-test" => {
                let val = args
                    .next()
                    .context("--smoke-test にはプロジェクト JSON パスが必要です")?;
                let path = PathBuf::from(val);
                project_override = Some(path.clone());
                smoke_project = Some(path);
                shutdown_daemon_on_exit = true;
            }
            "--help" | "-h" => {
                eprintln!(
                    "Usage: meditor-ui [--project <path.json>] [--socket <path>] [--project-id <id>] [--meditord <bin>] [--shutdown-daemon-on-exit] [--smoke-test <project.json>]"
                );
                std::process::exit(0);
            }
            other => bail!("不明な引数です: {other}"),
        }
    }

    if smoke_project.is_some() && socket_override.is_none() {
        let unique = format!("meditor-ui-smoke-{}.sock", std::process::id());
        socket_override = Some(env::temp_dir().join(unique));
    }

    let config = DaemonConfig::from_env_and_overrides(
        socket_override.as_deref(),
        project_override,
        project_id_override,
        daemon_bin,
        shutdown_daemon_on_exit,
    );

    Ok(LaunchOptions {
        config,
        smoke_project,
    })
}

struct HeadlessSoftwarePlatform {
    window: Rc<MinimalSoftwareWindow>,
    started: Instant,
}

impl Platform for HeadlessSoftwarePlatform {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        self.started.elapsed()
    }
}

fn run_smoke_test(config: &DaemonConfig) -> Result<()> {
    let mut spawned = ensure_daemon_running(config)?;
    let transport = default_daemon_transport(config.socket_path.clone());
    let mut ctrl = UiController::new(DaemonClient::new(transport));

    let outcome = (|| -> Result<()> {
        ctrl.refresh_all()
            .context("smoke: initial daemon load failed")?;
        ensure!(
            ctrl.state().connection == ConnectionStatus::Connected,
            "smoke: expected connected state"
        );
        ensure!(
            ctrl.state().current_frame.is_some(),
            "smoke: expected decoded JPEG preview frame"
        );

        let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
        window.set_size(PhysicalSize::new(1240, 780));
        slint::platform::set_platform(Box::new(HeadlessSoftwarePlatform {
            window: window.clone(),
            started: Instant::now(),
        }))
        .map_err(anyhow::Error::msg)?;

        let ui = CheckWindow::new().map_err(anyhow::Error::msg)?;
        sync_window(&ui, &ctrl);

        if let Some(first_sub_id) = ctrl.state().captions.first().map(|c| c.id.clone()) {
            ctrl.select_subtitle(&first_sub_id)?;
            ensure!(
                matches!(
                    ctrl.state().annotation_context,
                    Some(AttachedContextView::Subtitle(_))
                ),
                "smoke: expected subtitle attached context"
            );
            let ann_id = ctrl.submit_annotation("smoke test subtitle annotation")?;
            ensure!(
                ctrl.state().last_request_context_text.contains(&ann_id),
                "smoke: request context copy text missing annotation id"
            );
        }

        if let Some(first_track_id) = ctrl.state().tracks.first().map(|t| t.track_id.clone()) {
            let dur = ctrl.state().timeline_duration_us.max(500_000);
            let end = dur.clamp(100_000, 2_500_000);
            ctrl.select_waveform_span(&first_track_id, 0, end)?;
            ensure!(
                matches!(
                    ctrl.state().annotation_context,
                    Some(AttachedContextView::WaveformSpan(_))
                ),
                "smoke: expected waveform attached context"
            );
        }

        let before_us = ctrl.state().playhead_us;
        ctrl.step_frame(1)?;
        ensure!(
            ctrl.state().playhead_us >= before_us,
            "smoke: frame step did not advance"
        );
        sync_window(&ui, &ctrl);

        let mut pixel_buf = vec![Rgb8Pixel::default(); 1240 * 780];
        window.draw_if_needed(|renderer| {
            renderer.render(&mut pixel_buf, 1240);
        });
        let non_zero = pixel_buf.iter().any(|p| p.r != 0 || p.g != 0 || p.b != 0);
        ensure!(
            non_zero,
            "smoke: Slint software renderer produced blank buffer"
        );

        println!(
            "SMOKE PASS: project={} rev={} captions={} tracks={} open_annotations={}",
            ctrl.state().project_id,
            ctrl.state().revision,
            ctrl.state().captions.len(),
            ctrl.state().tracks.len(),
            ctrl.state().open_annotation_count()
        );
        Ok(())
    })();

    if config.shutdown_daemon_on_exit
        && let Some(mut child) = spawned.take()
    {
        let _ = ctrl.client().shutdown();
        let _ = child.wait();
    }

    outcome
}

fn main() -> Result<()> {
    let launch = parse_args()?;
    if launch.smoke_project.is_some() {
        return run_smoke_test(&launch.config);
    }

    let mut spawned = ensure_daemon_running(&launch.config);

    slint::BackendSelector::new()
        .backend_name("winit".into())
        .renderer_name("software".into())
        .select()
        .map_err(anyhow::Error::msg)?;
    let ui = CheckWindow::new().map_err(anyhow::Error::msg)?;

    let transport = default_daemon_transport(launch.config.socket_path.clone());
    let mut initial_ctrl = match &spawned {
        Ok(_) => UiController::new(DaemonClient::new(transport)),
        Err(err) => UiController::disconnected(DaemonClient::new(transport), format!("{err:#}")),
    };
    if spawned.is_ok() {
        let _ = initial_ctrl.refresh_all();
    }
    sync_window(&ui, &initial_ctrl);

    let ctrl = Rc::new(RefCell::new(initial_ctrl));
    bind_callbacks(&ui, &ctrl);

    let step_ms = (frame_duration_us(ctrl.borrow().state().fps) / 1_000).clamp(16, 200) as u64;
    let playback_timer = Timer::default();
    {
        let weak = ui.as_weak();
        let ctrl = Rc::clone(&ctrl);
        playback_timer.start(
            TimerMode::Repeated,
            Duration::from_millis(step_ms),
            move || {
                if let Some(ui) = weak.upgrade() {
                    let mut c = ctrl.borrow_mut();
                    if c.state().is_playing {
                        if let Err(err) = c.tick_playback() {
                            c.state_mut().is_playing = false;
                            c.state_mut().error_message = Some(format!("{err:#}"));
                        }
                        sync_window(&ui, &c);
                    }
                }
            },
        );
    }

    ui.run().map_err(anyhow::Error::msg)?;

    if launch.config.shutdown_daemon_on_exit
        && let Ok(Some(child)) = spawned.as_mut()
    {
        let _ = ctrl.borrow().client().shutdown();
        let _ = child.wait();
    }
    Ok(())
}
