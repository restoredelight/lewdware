use std::{path::PathBuf, process::Command};

pub fn temp_dir() -> PathBuf {
    std::env::temp_dir().join("lewdware-tmp")
}

/// Clears out [`temp_dir`] and recreates it, reclaiming whatever a crashed or force-killed engine
/// left behind (its `NamedTempFile`s never got to run their `Drop` cleanup).
///
/// Owned by the supervisor, which calls it just before spawning an engine: it is the one process
/// that knows no engine of its own is alive at that moment (it runs one session at a time and
/// only spawns the next after the last one's process has exited). Don't call it from an engine,
/// or anywhere else an engine might be running.
pub fn prepare_temp_dir() -> std::io::Result<PathBuf> {
    let dir = temp_dir();

    if let Err(err) = std::fs::remove_dir_all(&dir)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!("Failed to clear stale temp dir {}: {err}", dir.display());
    }

    std::fs::create_dir_all(&dir)?;

    Ok(dir)
}

/// I hate AppImages
#[cfg(target_os = "linux")]
pub fn sanitize_child_env(cmd: &mut std::process::Command) {
    let is_appimage = std::env::var("APPIMAGE").is_ok() || std::env::var("APPDIR").is_ok();
    if is_appimage {
        if let Ok(old_path) = std::env::var("LD_LIBRARY_PATH_OLD") {
            cmd.env("LD_LIBRARY_PATH", old_path);
        } else {
            cmd.env_remove("LD_LIBRARY_PATH");
        }
        cmd.env_remove("LD_PRELOAD");
    }
}

#[cfg(not(target_os = "linux"))]
pub fn sanitize_child_env(_cmd: &mut std::process::Command) {}

/// A bunch of fixes to make the config AppImage work
#[cfg(target_os = "linux")]
pub fn apply_wayland_preload_safeguards() {
    let is_appimage = std::env::var("APPIMAGE").is_ok() || std::env::var("APPDIR").is_ok();

    if !is_appimage {
        return;
    }

    // Disable DMA-BUF and Compositing Mode rendering paths
    if std::env::var("WEBKIT_DISABLE_DMABUF_RENDERER").is_err() {
        unsafe {
            std::env::set_var("WEBKIT_DISABLE_DMABUF_RENDERER", "1");
        }
    }
    if std::env::var("WEBKIT_DISABLE_COMPOSITING_MODE").is_err() {
        unsafe {
            std::env::set_var("WEBKIT_DISABLE_COMPOSITING_MODE", "1");
        }
    }

    // Preload host's libwayland-client.so.0 if running under Wayland
    let is_wayland = std::env::var("WAYLAND_DISPLAY").is_ok()
        || std::env::var("XDG_SESSION_TYPE")
            .is_ok_and(|val| val.trim().eq_ignore_ascii_case("wayland"));
    let has_preload = std::env::var("LD_PRELOAD").is_ok();
    let preload_attempted = std::env::var("LEWDWARE_APPIMAGE_WAYLAND_PRELOAD_ATTEMPTED").is_ok();

    if is_appimage && is_wayland && !has_preload && !preload_attempted {
        let candidate_paths = [
            "/usr/lib64/libwayland-client.so.0",
            "/usr/lib64/libwayland-client.so",
            "/lib64/libwayland-client.so.0",
            "/usr/lib/x86_64-linux-gnu/libwayland-client.so.0",
            "/lib/x86_64-linux-gnu/libwayland-client.so.0",
            "/usr/lib/libwayland-client.so.0",
            "/usr/lib/libwayland-client.so",
        ];

        #[cfg(target_pointer_width = "64")]
        let process_elf_class = 2; // ELFCLASS64
        #[cfg(target_pointer_width = "32")]
        let process_elf_class = 1; // ELFCLASS32

        let mut found_path = None;
        for path in &candidate_paths {
            let p = std::path::Path::new(path);
            if p.is_file()
                && let Ok(mut file) = std::fs::File::open(p)
            {
                use std::io::Read;
                let mut header = [0u8; 5];
                if file.read_exact(&mut header).is_ok()
                    && header[..4] == *b"\x7FELF"
                    && header[4] == process_elf_class
                {
                    found_path = Some(*path);
                    break;
                }
            }
        }

        if let Some(preload_path) = found_path {
            let exe = std::env::var_os("APPIMAGE")
                .map(std::path::PathBuf::from)
                .or_else(|| std::fs::read_link("/proc/self/exe").ok());

            if let Some(exe_path) = exe {
                use std::os::unix::ffi::OsStringExt;
                use std::os::unix::process::CommandExt;

                // Read raw process arguments from /proc/self/cmdline to be UTF-8 safe
                let args = if let Ok(cmdline) = std::fs::read("/proc/self/cmdline") {
                    cmdline
                        .split(|byte| *byte == 0)
                        .filter(|arg| !arg.is_empty())
                        .skip(1)
                        .map(|arg| std::ffi::OsString::from_vec(arg.to_vec()))
                        .collect::<Vec<_>>()
                } else {
                    Vec::new()
                };

                let error = std::process::Command::new(exe_path)
                    .args(args)
                    .env("LD_PRELOAD", preload_path)
                    .env("LEWDWARE_APPIMAGE_WAYLAND_PRELOAD_ATTEMPTED", "1")
                    .exec();
                tracing::error!(
                    "Lewdware AppImage Wayland preload skipped: failed to re-exec ({error:?})"
                );
            }
        }
    }
}

#[cfg(not(target_os = "linux"))]
pub fn apply_wayland_preload_safeguards() {}

/// Stops a command from opening a terminal window on Windows
#[cfg(windows)]
pub fn silence_command(cmd: &mut Command) {
    use std::os::windows::process::CommandExt;
    cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW
}

#[cfg(not(windows))]
pub fn silence_command(_: &mut Command) {}

/// Whether this process can reach a desktop: on Linux, whether `DISPLAY` or `WAYLAND_DISPLAY`
/// names one. An ssh login has neither, and nothing graphical started from it can work -- the
/// engine's windows, the tray, the stop shortcut, notifications. Elsewhere the desktop is not
/// something the environment carries, so this is always true.
pub fn has_display() -> bool {
    if !cfg!(target_os = "linux") {
        return true;
    }
    ["DISPLAY", "WAYLAND_DISPLAY"]
        .iter()
        .any(|var| std::env::var_os(var).is_some_and(|value| !value.is_empty()))
}
