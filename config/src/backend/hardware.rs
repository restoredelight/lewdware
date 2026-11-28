//! Asking the engine about the machine. Ported from `config/src-tauri/src/commands/hardware.rs`.
//!
//! The engine is the process that will actually open the windows and audio sinks, and it sees
//! devices differently from this one (it forces XWayland; audio ids carry the cpal host that
//! produced them). So it is run as a short-lived probe rather than measured here -- an id taken
//! from this process would be saved and then never match what the engine compares it against.

use std::process::Stdio;
use std::time::Duration;

use futures_lite::FutureExt as _;
use shared::audio::{self, AudioDeviceInfo, TestAudioResult};

/// Set while a development build is compiling the engine so a probe can run (see
/// [`ensure_engine_built`]). The pages say so instead of just waiting.
static BUILDING_ENGINE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether the engine is being compiled for the probes. Only ever true in a development build.
pub fn building_engine() -> bool {
    BUILDING_ENGINE.load(std::sync::atomic::Ordering::Relaxed)
}

/// With no engine installed, a development build finds the engine as `cargo run -p lewdware`, and
/// that compiles before it can answer, which takes far longer than any probe's limit. So build it
/// first, without a limit and once at a time, and let the probe's own limit time only the probe.
/// A release build never falls back to cargo, so this is a no-op there.
#[cfg(debug_assertions)]
async fn ensure_engine_built(command: &std::process::Command) -> anyhow::Result<()> {
    use std::sync::atomic::Ordering;
    static BUILD: smol::lock::Mutex<()> = smol::lock::Mutex::new(());

    if command.get_program() != "cargo" {
        return Ok(());
    }
    let _one_at_a_time = BUILD.lock().await;
    BUILDING_ENGINE.store(true, Ordering::Relaxed);
    let built = async_process::Command::new("cargo")
        .args(["build", "-p", "lewdware"])
        .current_dir(
            command
                .get_current_dir()
                .unwrap_or(std::path::Path::new(".")),
        )
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .output()
        .await;
    BUILDING_ENGINE.store(false, Ordering::Relaxed);
    let output = built.map_err(|e| anyhow::anyhow!("could not build the engine: {e}"))?;
    if !output.status.success() {
        anyhow::bail!(
            "building the engine failed: {}",
            String::from_utf8_lossy(&output.stderr)
                .lines()
                .rev()
                .take(8)
                .collect::<Vec<_>>()
                .into_iter()
                .rev()
                .collect::<Vec<_>>()
                .join("\n")
        );
    }
    Ok(())
}

#[cfg(not(debug_assertions))]
async fn ensure_engine_built(_: &std::process::Command) -> anyhow::Result<()> {
    Ok(())
}

/// Runs the engine binary with `args` and returns its stdout. The probe opens an event loop or an
/// audio device, so it is capped rather than allowed to hang the settings window.
async fn run_engine_probe(args: &[&str], timeout: Duration, what: &str) -> anyhow::Result<Vec<u8>> {
    let engine = shared::binaries::find_engine_binary()
        .ok_or_else(|| anyhow::anyhow!("could not find the lewdware-engine binary"))?;
    ensure_engine_built(&engine).await?;
    let mut command = async_process::Command::from(engine);
    command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let output = async { Some(command.output().await) }
        .or(async {
            smol::Timer::after(timeout).await;
            None
        })
        .await
        .ok_or_else(|| anyhow::anyhow!("timed out asking the engine to {what}"))?
        .map_err(|e| anyhow::anyhow!("could not run the engine to {what}: {e}"))?;

    if !output.status.success() {
        anyhow::bail!(
            "the engine could not {what}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
    }
    Ok(output.stdout)
}

pub async fn audio_devices() -> anyhow::Result<Vec<AudioDeviceInfo>> {
    let stdout = run_engine_probe(
        &[audio::LIST_AUDIO_DEVICES_COMMAND],
        Duration::from_secs(5),
        "list the audio devices",
    )
    .await?;
    serde_json::from_slice(&stdout)
        .map_err(|e| anyhow::anyhow!("could not read the engine's audio device list: {e}"))
}

/// Plays the test chime on `device` (the system default when `None`) and resolves once it has
/// finished, reporting whether the engine had to fall back to another device.
pub async fn test_audio(device: Option<String>) -> anyhow::Result<TestAudioResult> {
    let device = device.unwrap_or_else(|| audio::TEST_AUDIO_DEFAULT.to_string());
    let stdout = run_engine_probe(
        &[audio::TEST_AUDIO_COMMAND, &device],
        Duration::from_secs(15),
        "play the test sound",
    )
    .await?;
    serde_json::from_slice(&stdout)
        .map_err(|e| anyhow::anyhow!("could not read the engine's test sound result: {e}"))
}

/// Lists the monitors, primary first. Asked of the engine because this process and the engine
/// disagree about monitor names and geometry (the engine forces XWayland; see `shared::monitor`),
/// and an id measured here would be saved into `disabled_monitors` and then never match. No
/// fallback to this process's own view: a visible error beats a control that quietly does nothing.
pub async fn monitors() -> anyhow::Result<Vec<shared::monitor::MonitorInfo>> {
    let stdout = run_engine_probe(
        &[shared::monitor::LIST_MONITORS_COMMAND],
        Duration::from_secs(15),
        "list monitors",
    )
    .await?;
    let mut monitors: Vec<shared::monitor::MonitorInfo> = serde_json::from_slice(&stdout)
        .map_err(|e| anyhow::anyhow!("could not read the engine's monitor list: {e}"))?;
    if let Some(primary) = monitors.iter().position(|m| m.primary) {
        monitors.swap(0, primary);
    }
    Ok(monitors)
}
