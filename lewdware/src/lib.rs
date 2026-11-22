//! The engine: spawns and renders the session's windows, plays its media and runs its mode. The
//! supervisor starts it, through the `lewdware-engine` executable (`src/main.rs` in development,
//! a launcher loading the shared core in releases; see `core/`).

use anyhow::Result;
use clap::{Parser, Subcommand};
use pollster::block_on;
use shared::{schedule::SessionOverrides, user_config::load_config};
use uuid::Uuid;
use winit::event_loop::EventLoop;

use crate::{app::LewdwareApp, utils::report_fatal_startup_error, wgpu::WgpuState};

mod app;
mod audio;
mod cues;
mod error;
mod exec;
mod lua;
mod media;
mod monitor;
mod supervisor_link;
mod text_font;
mod utils;
mod video;
mod wgpu;
mod window;
mod zero_copy;

/// The engine is spawned by the supervisor, never launched by hand, so this is a machine-facing
/// interface rather than a user-facing one.
///
/// Note what is *not* here: the session's pack and mode. Those arrive in
/// `shared::schedule::SESSION_OVERRIDES_ENV` instead, because a command line is readable by every
/// process on the machine and the name of the loaded pack is not something to publish -- see that
/// constant's doc comment.
#[derive(Parser)]
#[command(name = "lewdware-engine")]
struct Cli {
    #[command(subcommand)]
    probe: Option<Probe>,

    /// Identifies this session to the supervisor's engine-link socket.
    #[arg(long)]
    control_token: Option<String>,

    #[arg(long)]
    dev: bool,

    /// The `lw dev` stream this session belongs to, which also turns on log forwarding.
    #[arg(long)]
    dev_stream_id: Option<Uuid>,
}

/// Short-lived probes run by the config app to ask the process that will actually open the display
/// and the audio device what it can see. Each prints JSON to stdout and exits without ever
/// becoming a session.
#[derive(Subcommand)]
enum Probe {
    #[command(name = shared::monitor::LIST_MONITORS_COMMAND)]
    ListMonitors,
    #[command(name = shared::audio::LIST_AUDIO_DEVICES_COMMAND)]
    ListAudioDevices,
    #[command(name = shared::audio::TEST_AUDIO_COMMAND)]
    TestAudio {
        /// `shared::audio::TEST_AUDIO_DEFAULT` for the system default device. Hyphens are allowed
        /// through because this is a cpal device id, not something a person types.
        #[arg(allow_hyphen_values = true)]
        device: String,
    },
}

/// Runs the engine with this process's command line, and returns its exit code:
/// [`shared::ipc::engine::MODE_COMPLETED_EXIT_CODE`] when the mode finished by itself, 0 otherwise.
pub fn run() -> Result<u8> {
    let cli = Cli::parse();

    // macOS: send notifications as Lewdware.app. Otherwise mac-notification-sys looks the sender
    // up with an AppleScript `id of application "use_default"`, which names no app, so AppleScript
    // asks the user where it is: a dialog this process can't show, which blocks it forever,
    // bouncing in the Dock. (An engine that failed to start hung there, its session stuck at
    // "Starting".) Fails only if already set.
    #[cfg(target_os = "macos")]
    let _ = notify_rust::set_application(shared::MACOS_BUNDLE_ID);

    // Handled before anything else: a probe is a short-lived run, not a session. It must not touch
    // the log file, the temp dir or the fd limit of a real engine that may be running at the same
    // time.
    if let Some(probe) = cli.probe {
        return match probe {
            Probe::ListMonitors => monitor::list_monitors(),
            Probe::ListAudioDevices => audio::list_audio_devices(),
            Probe::TestAudio { device } => audio::play_test_tone(
                (device != shared::audio::TEST_AUDIO_DEFAULT).then_some(device),
            ),
        }
        .map(|()| 0);
    }

    let Cli {
        control_token,
        dev: dev_mode,
        dev_stream_id,
        ..
    } = cli;

    let stop_rx = supervisor_link::connect(control_token.clone());
    if dev_mode && dev_stream_id.is_some() {
        shared::logging::set_log_handler(|record| {
            supervisor_link::report(shared::ipc::engine::EngineToSupervisor::Log { record });
        });
    }
    let _log_guard = shared::logging::init_with_id("lewdware", control_token)?;

    // Stale temp files from a crashed session are swept by the supervisor before it spawns us;
    // all we need is for the directory to exist.
    if let Err(err) = utils::ensure_temp_dir() {
        tracing::warn!("Failed to create temp dir: {err}");
    }

    utils::raise_fd_limit();

    let mut config = load_config().inspect_err(|err| report_fatal_startup_error(err))?;

    // Per-rule overrides from the supervisor (`design/scheduling.md`, SessionOverrides). Absent
    // for a manual session, which uses whatever `config.json` says. Read here rather than at the
    // top of `main` so that a malformed value is reported the same way a bad config is, over a link
    // that by now exists.
    let overrides = SessionOverrides::from_env()
        .inspect_err(|err| report_fatal_startup_error(err))?
        .unwrap_or_default();

    // Applied after `load_config` so an override beats the stored setting, and before anything
    // reads either. A pack override changes which options a per-pack mode (Timeline among them)
    // gets, since those are kept under the pack's name -- which is the intended behaviour, not a
    // side effect.
    if let Some(path) = overrides.pack_path {
        config.pack_path = Some(path);
    }
    if let Some(mode) = overrides.mode {
        config.mode = mode;
    }
    if let Some(path) = &config.pack_path {
        let _ = utils::SESSION_PACK.set(path.clone());
    }

    // Published before any media can start, since it is read once and cached the first time a sink
    // is opened.
    // Only the id: the stored name is a label for the config app's picker and has no bearing on
    // which device gets opened.
    audio::set_output_device(config.audio_device.as_ref().map(|device| device.id.clone()));

    tracing::debug!("{:?}", config);

    let mut event_loop_builder = EventLoop::with_user_event();

    #[cfg(target_os = "linux")]
    {
        use winit::platform::x11::EventLoopBuilderExtX11;

        // Wayland doesn't support a bunch of stuff we need (e.g. setting the position of windows).
        // So we use XWayland instead.
        event_loop_builder.with_x11();
    }

    // macOS: no Dock icon or menu bar of its own (its executable is inside Lewdware.app, which
    // would otherwise give it both). It still takes focus for prompts and text input.
    #[cfg(target_os = "macos")]
    {
        use winit::platform::macos::{ActivationPolicy, EventLoopBuilderExtMacOS};
        event_loop_builder.with_activation_policy(ActivationPolicy::Accessory);
    }

    let event_loop = event_loop_builder
        .build()
        .inspect_err(|err| report_fatal_startup_error(err))?;

    #[cfg(target_vendor = "apple")]
    utils::opt_in_secure_restorable_state();

    let proxy = event_loop.create_proxy();

    let wgpu_state = match block_on(WgpuState::new(event_loop.owned_display_handle())) {
        Ok(state) => Some(std::sync::Arc::new(state)),
        Err(err) => {
            tracing::warn!("GPU initialisation failed, falling back to software rendering: {err}");
            None
        }
    };

    {
        let proxy = proxy.clone();
        std::thread::spawn(move || {
            // The supervisor has told us to exit.
            if stop_rx.recv().is_ok() {
                let _ = proxy.send_event(app::UserEvent::Exit);
            }
        });
    }

    let mut app = LewdwareApp::new(wgpu_state, proxy, config, dev_mode)
        .inspect_err(|err| report_fatal_startup_error(err))?;
    event_loop.run_app(&mut app)?;

    Ok(if app.mode_completed {
        shared::ipc::engine::MODE_COMPLETED_EXIT_CODE
    } else {
        0
    })
}
