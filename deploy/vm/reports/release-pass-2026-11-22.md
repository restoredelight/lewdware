# Pre-release pass — 2026-11-22

This pass is the first install of the Linux packages built with the shared core and per-app
launchers (the layout from 2026-11-12). It ran in two rounds on Fedora 44 Plasma (Wayland):

- **Round 1** (`main` at `4a70beb`) ended early. The host was shared with other agents'
  builds, and a host OOM killed the VM.
- **Round 2** (`main` at `f001978` plus this branch's fixes) covered the installed build end to
  end: `lw pack`, config and the pack editor on Wayland with portals, wallpaper restore, tray,
  the M5 scheduling gate, and uninstall.

Ubuntu, Windows, macOS and sway were not tested; see the last section.

Evidence: [release-pass-2026-11-22](evidence/release-pass-2026-11-22/). Round 1 screenshots are
`plasma-*.png`, round 2 `r2-*.png`, and the uninstall check `r3-*.png`.

## Builds

- **Linux packages:** `deploy/linux/build_installer.sh`, run unchanged in the
  `localhost/lewdware-vm-builder:ubuntu24` image (Ubuntu 24.04, glibc 2.39, rustc 1.99.1). This
  run added the CI job's extra packages to that image (`rpm`, `libxkbcommon-x11-dev`,
  `libwayland-dev`, `libva-dev`, `libdrm-dev`, `file`, `wget`, `xdg-utils`). Limits: 4 CPUs,
  and 9 GiB (round 1) or 6 GiB (round 2). The static FFmpeg prefix came from
  `~/.cache/lewdware-vm-build/cache/ffmpeg-static-ubuntu24`. Its `.build-id` exactly matches the
  current `deploy/build_ffmpeg.sh` (versions and script hash `ac1459ff…`), and only the `.pc`
  prefixes were rewritten. avifenc was built by the script. Round 1's hashes are in
  `dist.sha256`. Round 2's final packages (with all of this branch's fixes) are in
  `dist-rebuild.sha256`.
- The only non-system libraries `bundle_lib` copied are `libbsd.so.0` and `libmd.so.0`. They are
  pulled in by libXdmcp and are harmless. `/usr/lib/lewdware` is now just the core (148 MB),
  the two launchers, those two libraries and `binaries/lewdware-avifenc`.
- `cargo test --release -p lewdware-config xdg_autostart` ran in the same container: 3 passed.
- **Windows (round 1):** a debug `core` build in the guest was started but abandoned when the
  host started swapping.

## Fedora 44 Plasma (Wayland), installed rpm

The guest is the managed baseline with the CI 0.0.2 rpm (old Tauri layout) installed. The new
package is also 0.0.2-1, so `dnf install ./lewdware.rpm` does nothing (bug 2). `dnf reinstall`
was used instead. The KDE session is native Wayland. The engine runs through XWayland, as
before.

### Install, `lw`, config and pack editor

| Check | Result |
| --- | --- |
| `dnf reinstall` over the CI 0.0.2 layout | Passed. The old bundled `.so` files and binaries were removed, the new tree installed, `rpm -V` was clean, and `ldd` found no missing libraries |
| `lw --version`, `lw pack new`, `lw mode build` | Passed |
| `lw pack add` with images, avifenc not on `PATH` | Round 1 **failed** (bug 1): every image's encode worker panicked with "avifenc binary not found". Round 2, with the fix, passed: 4 images, 1 AV1 video and 1 audio added, and `info`/`ls` were correct (`lw-pack-add-avifenc.txt`) |
| App menu | "Lewdware" and "Lewdware Pack Editor" listed with their icons, plus the "Stop Lewdware immediately" global shortcut (`r2-launcher.png`) |
| Config app on Wayland | Renders correctly (`plasma-config-open2.png`). Shows the renamed "Timeline" mode (`r2-config.png`) |
| GlobalShortcuts portal bind | Passed. On first start KDE showed "Global Shortcuts Requested — Stop Lewdware immediately — Shift+Esc", and OK bound it |
| Safety: desktop-managed stop-shortcut view (first time seen on screen) | Passed. The page shows "Registered with your desktop", a read-only Shift Esc, and "Change…" (`plasma-safety.png`). The portal is version 2 |
| "Change…" → `ConfigureShortcuts` | Partly passed. The supervisor's request launched `systemsettings kcm_keys --args com.lewdware.supervisor`, but System Settings opened on **Keyboard** rather than Shortcuts → Lewdware (bug 4) |
| Pack and mode pickers (xdg-desktop-portal-kde) | Passed. The pack loaded with its title, author and path, and the mode upload worked (`plasma-pack-picker.png`, `plasma-pack-selected.png`, `r2-mode.png`) |
| Sandbox session with the test pack | Passed. Image and video popups rendered (`plasma-session2.png`) |
| Stop shortcut (Shift+Esc via the portal) | Passed. Engine exited, supervisor alive, config shows Stopped (`plasma-after-shortcut.png`) |
| Pack editor on Wayland | Passed. It opened from the menu; Open pack… went through the KDE portal and showed thumbnails for images and video. Import → Add files… encoded a new PNG with the bundled avifenc (`r2-editor-*.png`) |

### Wallpaper and tray

The wallpaper-test mode in the "hold" scenario was used with images A and B from the `lw`-made
pack. The original was Plasma's stock image (plugin `org.kde.image`, `Image` empty).

| Check | Result |
| --- | --- |
| Set | Passed. `Image=file:///tmp/lewdware-tmp/….avif`, visibly A (`r2-wallpaper-a.png`) |
| Restore after Shift+Esc | Passed. `Image` back to empty, stock wallpaper visible, engine temp files gone (`r2-wallpaper-restored.png`) |
| Restore after config's Stop | Passed |
| Restore at the end of a fixed-length scheduled session, and when quiet hours stop one | Passed (below) |
| Restore after supervisor and engine were both SIGTERMed | Restored the next time a supervisor started (startup recovery from `wallpaper-snapshot.json`), not at the time. See note 7 |
| Tray "Open Lewdware" | Passed. Started a session, closed config, and used the tray menu (Running / Stop session / Open Lewdware). It launched the installed `/usr/bin/lewdware`, which showed the live session as Running (`r2-tray-menu.png`, `r2-tray-opened.png`) |

### Scheduling (M5 gate)

Rules were set by editing `config.json` with config closed, then restarting the supervisor
under the desktop session, so the firing times were exact. The enable toggle was exercised in
the UI. Grace notification on, cooldown 0. Times are UTC, which is the guest's zone.

| Gate item | Result |
| --- | --- |
| Autostart entry appears and disappears with the toggle | Passed. On: `~/.config/autostart/Lewdware.desktop` created (with this branch's `TryExec`). Off: removed. On again: recreated (`r2-sched-enabled.png`) |
| Scheduled window fires unattended | Passed. The 13:37 rule fired with no config running. The grace notification "Lewdware starting soon" (Cancel) appeared, then a session started and ran its fixed 3 minutes. It ended at 13:40:10 with the wallpaper restored, and the supervisor stayed resident (`r2-grace.png`, `r2-grace-cancelled.png`) |
| Grace notification's Cancel | Passed. Cancel was clicked within the 10 s lead on the 13:42 rule, and no session started (`r2-grace2.png`). A Cancel clicked after the lead has passed does nothing, and KDE leaves the notification up after the session starts (note 8) |
| Fires after login | Passed. With scheduling on, the VM was rebooted. At autologin, systemd's XDG autostart generator started the supervisor (`app-Lewdware@autostart.service`). The 13:53 rule fired with nothing else running (`r2-after-login-fired.png`) |
| Quiet hours stop a scheduled session | Passed. The 13:44 rule (5 minutes long) was stopped at the 13:46 quiet start, with the wallpaper restored (`r2-quiet-stopped.png`) |
| Quiet hours leave a manual session alone | Passed. A session launched from config at 13:46:45 (inside quiet hours) kept running across the 13:47 quiet end and the 13:49 quiet start (`r2-manual-in-quiet.png`) |

### Uninstall with scheduling on

| Check | Result |
| --- | --- |
| `dnf remove` with a scheduled session live | The session stopped and the wallpaper was restored (the scripts' `lewdware-supervisor stop` works). But **the supervisor kept running** from its deleted binary (bug 3) |
| After the fix (`32fb0e9`), `dnf remove` with the supervisor resident and a session live | Passed. No Lewdware process left, wallpaper restored (`r3-*.png`) |
| Autostart residue | Confirmed: `~/.config/autostart/Lewdware.desktop` stays, because no package script can remove a per-user file. After a reboot nothing started. systemd's generator skips the entry because its binary is missing, and it skips an old-style entry (auto-launch's, no `TryExec`) too, since it checks `Exec`. Runners that follow only the spec, such as xfce4-session, honour `TryExec` and nothing else. `16fb825` adds it (bug 5) |
| Other residue | `~/.local/share/lewdware` (logs, schedule state, storage) and `config.json` remain, as user data does. An empty `/tmp/lewdware-tmp` remains |

The Fedora Plasma overlay was reset afterwards.

## Bugs

1. **`lw pack add` can't encode images in any installed build** (high; fixed in `f4cb11e` on
   main). `lw` encodes in child copies of itself (`lw --encode-worker`), and those served the
   worker before anything had looked up the bundled avifenc. Installers put avifenc only beside
   the core, not on `PATH`. On developer machines avifenc is on `PATH`, which hid this. Fixed
   by looking the sidecar up before serving a worker, as the pack editor already does.
   Verified end to end in round 2.
2. **Same-version packages can't upgrade the CI 0.0.2 install** (medium, release process). Both
   are `0.0.2-1`, so dnf and apt treat the new package as already installed. Bump the version
   before publishing, or existing 0.0.2 users will keep the old Tauri layout.
3. **Package scripts never killed the supervisor** (high; fixed in `32fb0e9`). The deb
   preinst/prerm and rpm `%pre`/`%preun` ran `pkill -x lewdware-supervisor`, which compares the
   kernel's process name. That is cut to 15 characters, `lewdware-superv`, so it never matched,
   and pkill says so. After `dnf remove` the supervisor kept running from its deleted binary
   and would keep firing the schedule. On upgrade the old supervisor would keep running old
   code against the new install, which is the very thing these scripts exist to prevent. They
   now match `^/usr/lib/lewdware/lewdware-(engine|supervisor)( |$)` with `pkill -f`. Verified
   on the VM.
4. **KDE "Change…" opens System Settings on Keyboard, not the Lewdware shortcut** (low,
   probably upstream). The portal call works and System Settings opens, but the user has to go
   to Shortcuts → Lewdware Supervisor themselves.
5. **The Linux autostart entry outlives an uninstall** (low; mitigated in `16fb825`). It's a
   per-user file, so it can't go with the package. `16fb825` writes it with `TryExec`, so every
   spec-compliant desktop skips it while Lewdware isn't installed, and it works again on
   reinstall, since the config it came from still has scheduling on. It also quotes `Exec`:
   auto-launch wrote the path unquoted, which breaks a tarball install under a path with
   spaces. And it honours `XDG_CONFIG_HOME`. Linux now writes the entry itself; Windows and
   macOS still use auto-launch. Unit tests cover the entry and the enable/disable round trip.
6. **Cosmetic (fixed in `78ab8c1`):** the `.deb` was named `lewdware_0.0.2_x86_64.deb`. It is
   now `amd64`, Debian's name (the control file's `Architecture` already said so), and the
   release manifest's `linux-x64-deb` URL follows. Clients look the asset up by key.
7. **Note: a supervisor stopped by SIGTERM doesn't restore the wallpaper there and then.**
   `Stopping` records the stop and exits without stopping the engine. Restoration waits for the
   next supervisor start (startup recovery), which worked here. That is by design for logout,
   but a `systemctl --user stop` of a unit holding both leaves the session's wallpaper up until
   Lewdware next runs. This was seen only because `vmctl launch` runs config as a systemd
   *service*, so closing config tore down the supervisor and engine it had spawned. Desktop
   launches use scopes and don't do this.
8. **Note: grace notification UX.** KDE keeps "Lewdware starting soon — Cancel" on screen after
   the 10 s lead has passed and the session has started. A late Cancel then does nothing,
   silently.
9. **Note: a supervisor started without a display serves later sessions without one.** A
   supervisor started from an ssh shell with no `WAYLAND_DISPLAY`/`DISPLAY` was reused by a
   config launched later from the desktop. Its engines failed with "Failed to open connection
   to X server" (`r2-stale-supervisor-env.png`), and wallpaper capture refused safely ("no
   usable wallpaper tool"). Normal launches (desktop, autostart) carry the session's
   environment. A `lw` or ssh-started supervisor is the edge case.
10. **Note: the tray's "Open Lewdware" leaves a zombie.** The supervisor doesn't reap the config
    process it spawned, which shows as `[lewdware] <defunct>` after config exits. Harmless
    until the supervisor exits.
11. **Test tooling:** `vmctl sync` doesn't delete stale guest files. The Windows baseline has
    files from before the `pack-editor-core` `ops.rs`/`session.rs` → `mod.rs` moves, and those
    break the build (`E0761`). Refresh the baseline or make `sync` prune.

## Not tested, and why

- **Ubuntu 24.04 .deb:** the guest account `ashbythorpe` needs a sudo password. Earlier runs used
  an interactive sudo in the graphical terminal. It needs the password, or a NOPASSWD rule in
  the baseline.
- **fedora-44-sway:** the VM has no managed baseline (`.vmctl-base`), so testing would
  permanently modify its only disk. Making one (`vm-storage init`) restructures the VM's files,
  so that's left for the user to decide.
- **Debian 13 Xfce:** not reached. That's where `TryExec` (bug 5) matters, since xfce4-session
  is a spec-only autostart runner.
- **Windows** (scheduling, `lw pack`, the installer, MSI coexistence) and **macOS**: not this
  round, by instruction.
