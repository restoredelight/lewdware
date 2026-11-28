//! Scheduling: OS autostart for the supervisor, and telling a running supervisor about changes.
//! Ported from `config/src-tauri/src/{autostart.rs,commands/schedule.rs}`.

use anyhow::{anyhow, Context, Result};
#[cfg(not(target_os = "linux"))]
use auto_launch::{AutoLaunchBuilder, MacOSLaunchMode};
use shared::binaries::find_supervisor_binary_path;
use shared::ipc::control::{self, Request, Response};

/// The supervisor's "start at login" registration -- the only OS integration scheduling has
/// (`design/scheduling.md`). Never the engine. Linux has its own, `xdg_autostart`.
#[cfg(not(target_os = "linux"))]
fn auto_launch() -> Result<auto_launch::AutoLaunch> {
    let path = find_supervisor_binary_path().ok_or_else(|| {
        anyhow!("could not find an installed lewdware-supervisor binary to register")
    })?;
    AutoLaunchBuilder::new()
        .set_app_name("Lewdware")
        .set_app_path(&path.to_string_lossy())
        // macOS: the supervisor is its own helper app inside Lewdware.app (shared/src/
        // binaries.rs); this groups its login item under Lewdware in Login Items.
        .set_bundle_identifiers(&[shared::MACOS_BUNDLE_ID])
        .set_macos_launch_mode(MacOSLaunchMode::LaunchAgent)
        .build()
        .context("failed to build autostart registration")
}

/// Registers or deregisters autostart. Blocking.
#[cfg(not(target_os = "linux"))]
pub fn set_autostart(enabled: bool) -> Result<()> {
    let launcher = auto_launch()?;
    if enabled {
        launcher.enable().context("failed to register autostart")
    } else {
        launcher.disable().context("failed to deregister autostart")
    }
}

/// Registers or deregisters autostart. Blocking.
///
/// Linux writes its own XDG autostart entry rather than auto-launch's, for its `TryExec`. The
/// entry is per-user, so uninstalling the package can't remove it; without `TryExec` the desktop
/// would go on trying to start a supervisor that no longer exists at every login. With it,
/// desktops skip the entry while the supervisor is missing (XDG autostart spec), and it works
/// again if Lewdware is reinstalled, as the config it came from still has scheduling on.
#[cfg(target_os = "linux")]
pub fn set_autostart(enabled: bool) -> Result<()> {
    let dirs = xdg_autostart::dirs();
    if enabled {
        let path = find_supervisor_binary_path().ok_or_else(|| {
            anyhow!("could not find an installed lewdware-supervisor binary to register")
        })?;
        let dir = dirs
            .first()
            .ok_or_else(|| anyhow!("could not find the autostart directory"))?;
        xdg_autostart::enable(dir, &path).context("failed to register autostart")
    } else {
        dirs.iter()
            .try_for_each(|dir| xdg_autostart::disable(dir))
            .context("failed to deregister autostart")
    }
}

#[cfg(target_os = "linux")]
mod xdg_autostart {
    use std::path::{Path, PathBuf};

    /// The entry's file name: auto-launch's, so that an entry it wrote is replaced or removed.
    const FILE: &str = "Lewdware.desktop";

    /// Where to write (the first) and where else to clean up: `$XDG_CONFIG_HOME/autostart`,
    /// where desktops look, and `~/.config/autostart`, where auto-launch always wrote.
    pub fn dirs() -> Vec<PathBuf> {
        let mut dirs: Vec<PathBuf> = dirs::config_dir()
            .into_iter()
            .chain(dirs::home_dir().map(|home| home.join(".config")))
            .map(|config| config.join("autostart"))
            .collect();
        dirs.dedup();
        dirs
    }

    pub fn enable(dir: &Path, supervisor: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        std::fs::write(dir.join(FILE), entry(supervisor))
    }

    pub fn disable(dir: &Path) -> std::io::Result<()> {
        match std::fs::remove_file(dir.join(FILE)) {
            Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
            _ => Ok(()),
        }
    }

    pub fn entry(supervisor: &Path) -> String {
        let path = supervisor.to_string_lossy();
        format!(
            "[Desktop Entry]\n\
             Type=Application\n\
             Version=1.0\n\
             Name=Lewdware\n\
             Comment=Starts scheduled Lewdware sessions\n\
             Exec={}\n\
             TryExec={}\n\
             StartupNotify=false\n\
             Terminal=false\n",
            exec_value(&path),
            string_value(&path),
        )
    }

    /// The Desktop Entry spec's escapes for a string value.
    fn string_value(s: &str) -> String {
        s.replace('\\', "\\\\")
            .replace('\n', "\\n")
            .replace('\t', "\\t")
            .replace('\r', "\\r")
    }

    /// One quoted `Exec` argument: `"`, `` ` ``, `$` and `\` backslash-escaped inside the quotes
    /// and `%` doubled (it starts field codes), then the string-value escapes on top.
    fn exec_value(path: &str) -> String {
        let mut quoted = String::from('"');
        for c in path.chars() {
            match c {
                '"' | '`' | '$' | '\\' => {
                    quoted.push('\\');
                    quoted.push(c);
                }
                '%' => quoted.push_str("%%"),
                c => quoted.push(c),
            }
        }
        quoted.push('"');
        string_value(&quoted)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn entry_names_the_supervisor_in_exec_and_try_exec() {
            let entry = entry(Path::new("/usr/lib/lewdware/lewdware-supervisor"));
            assert!(entry.starts_with("[Desktop Entry]\n"));
            assert!(entry.contains("\nExec=\"/usr/lib/lewdware/lewdware-supervisor\"\n"));
            assert!(entry.contains("\nTryExec=/usr/lib/lewdware/lewdware-supervisor\n"));
            assert!(!entry.contains("Hidden"));
        }

        #[test]
        fn exec_quotes_and_escapes_awkward_paths() {
            let entry = entry(Path::new(r#"/home/a b/50% $x/"q"/lewdware-supervisor"#));
            // Quoted for the space; `$` and `"` backslash-escaped, and each of those backslashes
            // escaped again as a string value; `%` doubled. TryExec is a plain string.
            assert!(entry.contains(r#"Exec="/home/a b/50%% \\$x/\\"q\\"/lewdware-supervisor""#));
            assert!(entry.contains(r#"TryExec=/home/a b/50% $x/"q"/lewdware-supervisor"#));
        }

        #[test]
        fn enable_then_disable_leaves_nothing() {
            let dir = tempfile::tempdir().unwrap();
            let autostart = dir.path().join("autostart");
            enable(&autostart, Path::new("/opt/lw/lewdware-supervisor")).unwrap();
            assert!(autostart.join(FILE).exists());
            disable(&autostart).unwrap();
            assert!(!autostart.join(FILE).exists());
            // Already gone, or never there: not an error.
            disable(&autostart).unwrap();
            disable(&dir.path().join("missing")).unwrap();
        }
    }
}

/// Activates an enable/disable in the supervisor: starts one if enabling, but never spawns one
/// just to tell it to stop. Best-effort.
pub async fn apply_enabled(enabled: bool) {
    if enabled {
        let _ = control::ensure_supervisor_running().await;
    }
    let _ = control::request(&Request::ReloadConfig).await;
}

/// Passes an already-saved schedule change to the supervisor, starting one if scheduling is
/// enabled. Best-effort: the save already happened, and a failure here mustn't undo it.
pub async fn reload() {
    if control::ensure_supervisor_running().await.is_ok() {
        let _ = control::request(&Request::ReloadConfig).await;
    }
}

/// Ends a running schedule pause early. No reachable supervisor means nothing is paused.
pub async fn resume() -> Result<()> {
    match control::request(&Request::ResumeSchedule).await? {
        Response::Error { message } => Err(anyhow!(message)),
        _ => Ok(()),
    }
}
