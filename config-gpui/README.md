# config-gpui

The config app, built on [gpui](https://gpui.rs) via [GPUI Kit](https://gpui-kit.com). It
replaced the Tauri + Svelte app (`config/`, deleted in November 2026). The package is
`lewdware-config` and the binary `lewdware`: the tray's "Open Lewdware" and
`shared::binaries::find_config_binary` look for those names.

```sh
cargo run -p lewdware-config
```

## Layout

| Path | What it is |
| --- | --- |
| `src/main.rs` | Single-instance handoff, then opens the window. |
| `src/theme.rs` | Re-exports `shared_gpui::theme` and adds the window themes' faces for the Window style previews. |
| `src/store.rs` | All app state in one gpui entity: config, loaded pack, the selected mode's schema, supervisor status, task feedback. |
| `src/backend/` | Non-UI logic: packs, modes, schedule, supervisor, wallpaper, diagnostics, hardware probes. Works on `shared` types directly. |
| `src/shell.rs` | Update banner, sidebar, session control, task status, and page switching. |
| `src/pages/` | One view per settings page, created when its tab is first shown. |
| `src/keys.rs` | gpui keystroke to stored stop shortcut. |
| `src/single_instance.rs` | A second launch asks the running instance to show itself, then exits. |
| `src/probe.rs` | `lewdware --probe SCRIPT LOG`: a headless stand-in that runs the backend from a script, for machines that can't run gpui (the macOS VMs have no Metal). |
| `scripts/ui-check.sh` | Runs the app on a private headless display and drives it (see below). |

The design tokens, UI fonts, components (`ui`) and async runtime (`runtime`, smol) live in
[`shared-gpui/`](../shared-gpui), shared with the pack editor. The style guide is
[`DESIGN.md`](../DESIGN.md).

## Behaviour worth knowing

Every page is there: Pack & mode, Safety, Monitors, Audio, Window style, Scheduling and
Diagnostics, plus the shell (sidebar, session control, task status), the update banner, and
single-instance handling.

- **Views call `shared` directly.** There's no IPC between UI and backend (the Tauri app had ~30
  commands and a DTO layer); only the supervisor is talked to over IPC.
- **Mode options are resolved synchronously** from the store on every render, so switching mode
  never briefly shows the old mode's options.
- **A pack that fails to load is explained on the Pack & mode page** (`PackProblem` in
  `src/backend/pack.rs`): an older format says to re-import or rebuild it in the pack editor, and
  Launch is off until another pack is chosen.
- **Busy feedback never flashes.** `shared-gpui`'s `busy::Gate` shows a spinner (`ui::Spinner`,
  also on `Button::loading` and `ui::busy_status`) only after 250ms, and keeps it 300ms.
- **Dev builds build the engine before probing.** With no engine installed the probes first run
  `cargo build -p lewdware` without a time limit, and the pages say so meanwhile.
- **Saves can't land out of order.** Each save carries a generation; an older write never
  overwrites a newer one. Schedule edits reload the supervisor only after their write has landed.
- **Linux autostart is written by the app itself** (`~/.config/autostart/Lewdware.desktop`, with
  `TryExec` and a quoted `Exec`, honouring `XDG_CONFIG_HOME`); Windows and macOS use
  auto-launch.

## Packaging

The package's binary is `lewdware`; the tray's "Open Lewdware" and
`shared::binaries::find_config_binary` look for it. There's no bundler, so the installers supply
the rest: `deploy/linux/com.lewdware.config.desktop` (named after the window's app id, which is
how Linux desktops find its icon) and the icons from `assets/icons/`; `deploy/macos/bundle.sh`
writes `Lewdware.app`'s Info.plist (bundle id `com.lewdware`); `build.rs` embeds the Windows icon.
In releases the code is in the shared core (`core/`) and `lewdware` is a launcher for it.

## Checking UI changes

`scripts/ui-check.sh` runs the app on a private Xvfb display, sends it clicks, keys, drags and
scrolls with xdotool, takes screenshots, and can print the config as saved. It's isolated from the
real installation:

- throwaway XDG directories, seeded with a copy of your config (or `--fresh`, or `--config FILE`);
- a private network namespace, so a running supervisor can't be reached;
- no supervisor to start: the app runs from a directory holding only itself and the engine, so
  Launch and enabling scheduling fail with an error rather than starting anything.

```sh
# Open Safety, record Ctrl+Q as the stop shortcut, and show what was saved.
config-gpui/scripts/ui-check.sh /tmp/ui click 60 130 click 880 207 key ctrl+q shot safety config
```

The window fills the 1000x720 virtual screen, so coordinates are window coordinates. The sidebar
items sit at x=60, y = 93 (Pack & mode), 130, 167, 204, 241, 278 and 338 (Diagnostics). Take a
`shot` first to find anything else: layouts shift when text wraps. The comment at the top of the
script lists every step and option.

Limits: it runs the X11 backend with software Vulkan, so it checks layout, rendering and
interaction but not Wayland-specific behaviour. Anything that goes through desktop portals (the
file pickers) opens on the real desktop, so don't click "Choose..." in a run. Pages that probe the
engine (Audio, Monitors) need `cargo build -p lewdware` first and `--settle 10` or so.

## Known caveats

Things that are knowingly wrong or missing.

### Build

- **Never enable zbus's `tokio` feature.** If anything in the same `cargo` invocation enables
  it (directly, or through ashpd's or ksni's `tokio` feature), Cargo switches zbus to
  tokio for the whole binary, and gpui's own portal and accessibility code then panics at
  startup with "there is no reactor running". rfd 0.18 handles portals without selecting a
  zbus runtime; ashpd and ksni use async-io, and zbus 6 uses `default-rt`. Nothing in the
  workspace enables it (and no crate depends on tokio at all any more), so a workspace-wide `cargo build` is fine; check
  `cargo tree --workspace -e features -i zbus@6.3.0` when adding a dependency that talks D-Bus.
- **Linux needs `libxkbcommon-x11` dev headers** (`libxkbcommon-x11-devel` on Fedora,
  `libxkbcommon-x11-dev` on Ubuntu).

### Behaviour

- **Stop shortcut on non-QWERTY layouts.** The supervisor matches `Key::code` as a DOM
  *physical* key position (`supervisor/src/stop_key.rs`). The webview reported that directly;
  gpui only reports the layout's key. `keys.rs` derives the code as if the layout were US
  QWERTY, which is exact for non-letter keys and QWERTY-family layouts. On AZERTY or Dvorak, a
  letter is recorded at its QWERTY position. Fixing it needs the platform scan code, which gpui
  doesn't expose.
- **On the GlobalShortcuts portal, the desktop owns the stop shortcut.** The supervisor passes
  the configured key only as `preferred_trigger`. KDE uses it on the first bind and keeps its
  stored trigger after that (`~/.config/kglobalshortcutsrc`, `[com.lewdware.supervisor]`), which
  is how global shortcuts are meant to work. The supervisor reports this as
  `StopShortcutStatus::Registered { managed_by_desktop: true, .. }`. Safety then shows the
  desktop's trigger read-only instead of the recorder, and the session control shows that trigger
  too. Where the portal is version 2 (`can_configure`), "Change..." sends
  `Request::ConfigureStopShortcut`, and the supervisor calls `ConfigureShortcuts` on its session,
  which opens the desktop's own settings for the shortcut. Older portals get a line pointing to
  the desktop's settings instead. The configured key still seeds the first bind, but it can't be
  changed from here until the desktop forgets its binding. Seen working on KDE Plasma (Wayland)
  in the 2026-11-22 pass, except that KDE opens System Settings on Keyboard rather than on the
  Lewdware shortcut (probably upstream). GNOME's gsettings path and X11/Windows/macOS still use
  the recorded key.
- **macOS Input Monitoring warning not seen on screen.** The supervisor reports
  `PermissionRequired` and the Safety page shows the warning and "Open settings" from it. The
  supervisor side, the macOS prompt and the settings link were tested on the macOS VM, but the
  page itself needs Metal, so it hasn't been looked at.
- **Numeric fields commit on Enter or leaving the field**, not on every keystroke. (Scheduling's
  times use `shared_gpui::time_field::TimeField`, which emits every change and can't hold an
  invalid time.)
- **The window icon comes from the installers.** gpui can't set one at runtime on Linux; the
  desktop file named after the app id (`com.lewdware.config`) supplies it, so a `cargo run`
  build shows a generic icon. On Windows it's the exe's embedded icon (`build.rs`), on macOS
  the bundle's.

### Look and feel

- **Only Inter's Latin subset is loaded.** The latin-ext subset shares the family name, and
  loading both risks picking the subset with no basic Latin. Accented characters fall back to
  a system font.
- **Keyboard navigation is there but partly bare.** Tab/Shift+Tab walk every control with a
  hot-pink focus ring (keyboard focus only), dialogs trap Tab, and radios, selects and the days
  strip take arrow keys (`shared-gpui/src/ui.rs`). Not yet scrolled into view when focused: the
  ad-hoc clickable rows built with `KeyboardFocus` (mode rows, group headers, monitor rows, help
  and overrides links); the shared controls and text fields do scroll the page. The mode list
  walks its rows with arrows (focus only, Space/Enter chooses, Delete removes an uploaded mode).
  The sliders keep gpui-component's own focus look.
- **Theme previews: text selection uses the app's colours**, not each theme's own `selection`
  colours. gpui-component's input takes its selection colour from the global theme.
- **Theme previews: a held bevelled button doesn't sink.** The webview shifted the label 1px to
  imitate Win95's pressed face (`bevel::button`); here a held button only changes colour.
- **No echo frame on the task status toast or menus.** They have the hard offset shadow; only
  the dialog has the spawned-window echo from [`DESIGN.md`](../DESIGN.md).
- **A nav item can keep its hover colour** after the pointer jumps straight to another item.
  Seen only under xdotool, which moves the pointer instantly; probably not reachable by hand.

### Testing so far

Exercised with `ui-check.sh`, each change checked against the saved config:

- **Pack & mode:** sliders (including logarithmic ones), typed numbers, enums, optional options,
  `show_when`, collapsing groups, switching mode (Timeline pinned to the pack), permission hints
  and their greyed-out options, removing a pack and an uploaded mode through the dialog.
- **Safety:** recording a shortcut, the permission toggles, the wallpaper restore choice.
- **Monitors:** select, drawing/moving/resizing an area, snapping, presets, typed values and
  clamping, switching a monitor off.
- **Audio:** the device select, rescan, the volume sliders.
- **Window style:** theme and appearance selection, hover, typing in a preview.
- **Scheduling:** days, timing modes, time validation, frequency, session length, overrides, the
  help text, adding and removing rules and quiet periods, pacing, grace, and the enable switch's
  failure path.
- **Diagnostics:** filters, search, follow-newest, copying.
- **Shell:** navigation, Launch's failure path, the update banner (forced on) and its dismiss,
  single-instance handoff.

Native checks now cover successful Launch/Stop, real scheduling activation and cleanup, all four
file pickers, Test sound, and the live update backend. The gpui app was also built and exercised
on Windows, including its embedded icon. See the [2026-11-11 test report](../deploy/vm/reports/gpui-flows-2026-11-11.md)
for platform/build scope, evidence, and the initial Windows probe timeout that passed on retest.

The [2026-11-22 release pass](../deploy/vm/reports/release-pass-2026-11-22.md) installed the
Linux rpm on KDE Plasma (Wayland) and checked the app end to end there: portal file pickers, the
desktop-managed stop shortcut, a session, wallpaper restore, the tray's "Open Lewdware" against
the installed build, scheduling, and uninstall.

Not yet: the gpui app on macOS (the VMs have no Metal; `--probe` covers the backend there), and
installing the macOS `.pkg` (including the hand-written `.app`) and the Windows installer.
