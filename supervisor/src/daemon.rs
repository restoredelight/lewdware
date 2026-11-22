use std::fs::File;

use anyhow::{Context, Result};
use async_channel as mpsc;
use shared::sync::watch;
use shared::user_config::AppConfig;

use crate::control::{Control, ControlMessage};

pub fn run() -> Result<()> {
    let _log_guard = shared::logging::init("lewdware-supervisor")?;

    // Checked before taking the lock. The lock and the control socket are per user, not per
    // login, so a supervisor started over ssh would be found and reused by the desktop session --
    // and every engine it spawned would inherit its display-less environment.
    if !shared::utils::has_display() {
        tracing::warn!(
            "not starting: no graphical session (neither DISPLAY nor WAYLAND_DISPLAY is set)"
        );
        anyhow::bail!(
            "no graphical session to run in (neither DISPLAY nor WAYLAND_DISPLAY is set)"
        );
    }

    let lock_path = dirs::runtime_dir()
        .unwrap_or_else(std::env::temp_dir)
        .join("lewdware-supervisor.lock");
    let lock_file = File::create(&lock_path).context("failed to create lock file")?;
    if lock_file.try_lock().is_err() {
        tracing::info!("another supervisor instance is already running");
        return Ok(());
    }

    // If a previous run died mid-episode it may have left a pack's wallpaper on the desktop.
    crate::wallpaper::recover_stranded();

    // Loaded once, synchronously, before the async executor is running -- both the stop shortcut
    // (unchanged) and the schedule engine (new) need their initial values before anything else
    // spins up.
    let config = shared::user_config::load_config().unwrap_or_else(|err| {
        tracing::warn!("failed to load user config, falling back to defaults: {err}");
        AppConfig::default()
    });

    #[cfg(target_os = "linux")]
    return run_linux(config);
    #[cfg(not(target_os = "linux"))]
    return run_non_linux(config);
}

#[cfg(target_os = "linux")]
fn run_linux(config: AppConfig) -> Result<()> {
    smol::block_on(async {
        let (control_tx, control_rx) = mpsc::bounded::<ControlMessage>(64);
        // No icon is created here: the tray task starts empty and only shows one once `Control`
        // publishes a state that warrants it.
        let tray = crate::tray::spawn(control_tx.clone());
        run_services(control_tx, control_rx, config, tray).await;
        Ok(())
    })
}

/// The tray must live on the thread running the OS event loop, so on these platforms the main
/// thread belongs to `tao` and the services run beside it.
#[cfg(not(target_os = "linux"))]
fn run_non_linux(config: AppConfig) -> Result<()> {
    use tao::event_loop::EventLoopBuilder;

    let (control_tx, control_rx) = mpsc::bounded::<ControlMessage>(64);

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<crate::tray::TrayView>::with_user_event().build();
    // macOS: a menu bar extra, not an app. Its executable is inside Lewdware.app, which would
    // otherwise give it a Dock icon of its own, and starting it would take focus from whatever
    // the user is doing.
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
        event_loop.set_activate_ignoring_other_apps(false);
    }
    let proxy = event_loop.create_proxy();

    let tray_control_tx = control_tx.clone();
    let loop_control_tx = control_tx.clone();
    let tray = crate::tray::spawn(tray_control_tx, proxy);

    std::thread::spawn(move || {
        smol::block_on(run_services(control_tx, control_rx, config, tray));
    });

    crate::tray::run_event_loop(event_loop, loop_control_tx)
}

async fn run_services(
    control_tx: mpsc::Sender<ControlMessage>,
    control_rx: mpsc::Receiver<ControlMessage>,
    config: AppConfig,
    tray: crate::tray::TrayUpdater,
) {
    let stop_shortcut =
        crate::stop_key::StopShortcut::spawn(control_tx.clone(), config.stop_button);
    // Before anything else can stop us: the schedule engine reads every gap in its own uptime as
    // evidence about the user, so a stop that arrives unannounced is a stop that gets misread.
    crate::shutdown::spawn(control_tx.clone());

    // Push side of `Request::Subscribe`: Control publishes, the IPC server streams to
    // subscribers. Seeded with an idle status so a subscriber that connects before Control's
    // first publish still gets a coherent snapshot.
    let (status_tx, status_rx) = watch::channel(shared::ipc::control::StatusInfo {
        session: shared::ipc::control::SessionState::Idle,
        stop_shortcut: Default::default(),
        session_kind: None,
        mode_path: None,
        warning: None,
        last_runtime_error: None,
        last_exit: None,
        schedule: shared::ipc::control::ScheduleStatus {
            enabled: config.schedule.enabled,
            next_exact_session: None,
            next_opportunity: None,
            budget_remaining: 0,
            budget_total: 0,
            cooldown_until: None,
        },
    });
    // Development records are ephemeral and session-scoped. A bounded broadcast channel keeps a
    // slow or disconnected `lw mode dev` client from back-pressuring the engine.
    // `async-broadcast` is a ring only while it has an active receiver, so the server keeps an
    // inactive one and activates a fresh receiver (starting at the tail) per subscriber.
    let (mut dev_log_tx, dev_log_rx) = async_broadcast::broadcast(1024);
    // Overflow drops the oldest record instead of blocking the sender; a lagging receiver skips.
    dev_log_tx.set_overflow(true);
    let dev_log_rx = dev_log_rx.deactivate();

    {
        let control_tx = control_tx.clone();
        smol::spawn(async move {
            if let Err(err) = crate::ipc_server::run(control_tx, status_rx, dev_log_rx).await {
                tracing::error!("ipc server exited: {err}");
            }
        })
        .detach();
    }
    {
        let control_tx = control_tx.clone();
        smol::spawn(async move {
            if let Err(err) = crate::engine_link::run(control_tx).await {
                tracing::error!("engine link server exited: {err}");
            }
        })
        .detach();
    }

    Control::new(
        control_tx,
        config.schedule,
        status_tx,
        dev_log_tx,
        tray,
        stop_shortcut,
    )
    .run(control_rx)
    .await;
}
