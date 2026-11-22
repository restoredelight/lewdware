# Pre-release pass — 2026-11-22

A partial pre-release pass of `main` at `4a70beb` ("Tidy the workspace"). Its main result is
the first install of the Linux packages built with the shared core and per-app launchers (the
layout from 2026-11-12). Three things limited it. The host was shared with other agents'
builds, and a host OOM killed the Fedora VM partway through. After that there wasn't enough
free memory to boot another VM safely. The Ubuntu guest also has no non-interactive sudo.
Most of the planned matrix was not reached. Each untested item is listed below with the reason.

Evidence: [release-pass-2026-11-22](evidence/release-pass-2026-11-22/).

## Builds

- **Linux packages:** `deploy/linux/build_installer.sh` at `4a70beb`, run unchanged in the
  `localhost/lewdware-vm-builder:ubuntu24` image (Ubuntu 24.04, glibc 2.39, rustc 1.99.1). This
  run added the CI job's extra packages to that image (`rpm`, `libxkbcommon-x11-dev`,
  `libwayland-dev`, `libva-dev`, `libdrm-dev`, `file`, `wget`, `xdg-utils`). Limits: 4 CPUs and
  9 GiB. The static FFmpeg prefix came from `~/.cache/lewdware-vm-build/cache/ffmpeg-static-ubuntu24`.
  Its `.build-id` exactly matches the current `deploy/build_ffmpeg.sh` (versions and script
  hash `ac1459ff…`), and only the `.pc` prefixes were rewritten. avifenc was built by the
  script. The build succeeded and produced `.deb`, `.rpm` and `.tar.gz` (hashes in
  `dist.sha256`).
- The only non-system libraries `bundle_lib` copied are `libbsd.so.0` and `libmd.so.0`. They are
  pulled in by libXdmcp and are harmless. `/usr/lib/lewdware` is now just the core (147 MB),
  the two launchers, those two libraries and `binaries/lewdware-avifenc`.
- **Windows:** a debug `core` build in the guest (`win-build.ps1 -Targets core`) was started but
  abandoned when the host started swapping. See "Not tested".

## Fedora 44 Plasma (Wayland), installed rpm

The guest is the managed baseline with the CI 0.0.2 rpm (old Tauri layout) installed. The new
package is also 0.0.2-1, so `dnf install ./lewdware.rpm` reports "already installed" and does
nothing. `dnf reinstall` was used instead.

| Check | Result |
| --- | --- |
| `dnf reinstall` over the CI 0.0.2 layout | Passed. The old bundled `.so` files and binaries were removed, the new tree installed, `rpm -V` was clean, and `ldd` found no missing libraries |
| `lw --version` / `lw pack new` | Passed (`created test.lwpack (tester.release-pass)`) |
| `lw pack add` with images | **Failed**: every image's encode worker panicked with "avifenc binary not found", and the add rolled back ("nothing was changed"). See bug 1. Passed with the sidecar directory put on `PATH`: 4 images, 1 AV1 video and 1 audio added, `info`/`ls` correct |
| `lw mode build` (installed `lw`) | Passed (`dev-modes/wallpaper-test`) |
| Config app opens (native Wayland session, KDE portal) | Passed; renders correctly (`plasma-config-open2.png`) |
| GlobalShortcuts portal bind | Passed. On first start KDE showed "Global Shortcuts Requested — Stop Lewdware immediately — Shift+Esc", and OK bound it |
| Safety: desktop-managed stop-shortcut view (first time seen on screen) | Passed. The page shows "Registered with your desktop", a read-only Shift Esc, and "Change…" (`plasma-safety.png`). The portal is version 2 |
| "Change…" → `ConfigureShortcuts` | Partly passed. The supervisor's request launched `systemsettings kcm_keys --args com.lewdware.supervisor`, but System Settings opened on **Keyboard** rather than Shortcuts → Lewdware. Looks like KDE's handling; see bug 3 |
| Pack picker (xdg-desktop-portal-kde file dialog) | Passed. The KDE "Choose a pack" dialog had the Pack filter; the typed path loaded the pack, which showed its title, author and path (`plasma-pack-picker.png`, `plasma-pack-selected.png`) |
| Launch (Sandbox, test pack) | Passed. Engine `/usr/lib/lewdware/lewdware-engine` spawned by the installed supervisor. Image and video popups rendered and the tray icon appeared (`plasma-session*.png`) |
| Stop shortcut (Shift+Esc via the portal) | Passed. Popups gone, engine process exited, supervisor alive, config shows Stopped (`plasma-after-shortcut.png`) |
| Wallpaper change/restore | Not reached. The host OOM-killed the VM (`Out of memory: Killed process … (fedora-44-plasm)`) while the wallpaper-test mode was being uploaded |

The VM was left stopped with its overlay **not** reset. It still holds the new rpm, the test
pack (`~/test.lwpack`) and the built wallpaper-test mode, so a follow-up can resume. Reset it
with `vm-storage --vm fedora-44-plasma reset --discard` when that's no longer wanted.

## Bugs

1. **`lw pack add` can't encode images in any installed build** (high; fixed in `9eff11d`). `lw`
   encodes in child copies of itself (`lw --encode-worker`). `lw::run` served the worker
   before `handle_pack_command` called `shared::binaries::use_bundled_avifenc()`, so only
   the parent process knew where the sidecar was. Installers put avifenc only in
   `lib/lewdware/binaries/` (Windows: `binaries\`), not on `PATH`. On a developer machine
   avifenc is on `PATH`, which hid this. Repro: install the rpm/deb, then run `lw pack new p.lwpack` and
   `lw pack add p.lwpack some.png`. The pack editor already looks the sidecar up before
   serving a worker ("First, because encode workers need it too"). The fix does the same in
   `lw::run` and removes the parent-only call. Checked with `cargo check`/`clippy`/`fmt` on
   `lw`, and the `PATH` workaround above confirms the diagnosis. There is no automated test:
   it needs the installed layout, where the sidecar sits beside the core and isn't on `PATH`.
   **The rebuilt package has not been reinstalled to confirm the fix end to end.**
2. **Same-version packages can't upgrade the CI 0.0.2 install** (medium, release process).
   Both are `0.0.2-1`, so dnf and apt treat the new package as already installed. Bump the
   version before publishing, or existing 0.0.2 users will keep the old Tauri layout.
3. **KDE "Change…" opens System Settings on Keyboard, not the Lewdware shortcut** (low,
   probably upstream). The portal call works and System Settings opens, but the user has to
   go to Shortcuts → Lewdware Supervisor themselves. Possibly KDE ignoring the `kcm_keys`
   argument on Plasma 6.8. Not investigated further.
4. **Cosmetic:** the `.deb` is named `lewdware_0.0.2_x86_64.deb`. The Debian convention is
   `amd64` (the control file's `Architecture` is correctly `amd64`).
5. **Test tooling:** `vmctl sync` doesn't delete stale guest files. This is documented, but the
   Windows baseline has files from before `pack-editor-core`'s `ops.rs` → `ops/mod.rs` and
   `session.rs` → `session/mod.rs` moves, and those break the build (`E0761`). This run
   deleted the eight untracked `.rs`/`.sql` files by hand. Refresh the baseline or make
   `sync` prune.

## Not tested, and why

- **Ubuntu 24.04 .deb:** the guest account `ashbythorpe` needs a sudo password. Earlier runs
  used an interactive sudo in the graphical terminal. Booted, pushed the package, found no
  sudo, and shut down/reset. Needs the password, or a NOPASSWD rule in the baseline.
- **Debian 13 Xfce tarball, fedora-44-sway:** not reached.
- **Tray "Open Lewdware" against an installed build, uninstall residue (autostart file left in
  `~/.config/autostart` after `dnf remove`):** not reached. Note that neither `%preun` nor the deb
  `prerm` removes the per-user `Lewdware.desktop` autostart entry that config's scheduling
  toggle creates (the `auto-launch` crate writes to `$HOME/.config/autostart`). An uninstall
  with scheduling on will very likely leave an entry pointing at a deleted
  `/usr/lib/lewdware/lewdware-supervisor`. This comes from reading the package scripts and was
  not observed.
- **Scheduling (M5 gate)** on Linux and Windows, and the macOS supervisor-only parts: not
  reached.
- **`lw pack` on Windows**, the Windows installer and the `.msi` coexistence note: the guest
  build was abandoned. It needed the stale-file cleanup (bug 5), and with the Linux build, the
  Windows guest and other agents' builds and engine on the host, swap filled and load reached
  24. Host memory stayed under 3.5 GiB free after that, below `vmctl up`'s guard for even a
  2–2.5 GiB guest.
