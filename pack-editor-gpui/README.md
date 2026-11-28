# pack-editor-gpui

The pack editor, built on gpui. It replaced the Tauri + Svelte app (`pack-editor/`, deleted in
November 2026). The package and binary are both `lewdware-pack-editor`. In releases its code is
in the shared core (`core/`) and its executable is a launcher (`launcher/`), but it's still an
app of its own, with its own desktop entry and, on macOS, its own `.app`. It edits packs through
`pack-editor-core`'s synchronous `Session`; read
[`design/editor-model.md`](../design/editor-model.md) first.

```sh
cargo run -p lewdware-pack-editor
```

Never enable zbus's `tokio` feature anywhere in the workspace; see `config-gpui/README.md`,
"Build".

## Layout

| Path | What it is |
| --- | --- |
| `src/main.rs` | Logging, sidecar binary paths, shortcuts, the window. |
| `src/app.rs` | The root view: start screen (new, open, recent packs) and the lifecycle -- open, autosave, a draft's first save, save as, close (committing first, or asking what to do with a draft). Actions `Undo`, `Redo`, `Save`, `SaveAs`, `ClosePack`. |
| `src/editor.rs` | `Editor`: one open pack's `Session` as a gpui entity. Emits `EditorEvent::Changed(Changes)`. |
| `src/shell.rs` | The open pack's window: toolbar, sidebar, and switching between views. |
| `src/views/` | The views, one module per area (below), plus `media_slot.rs` for the wallpaper/splash/stage slots. |
| `src/imports.rs` | The import window (progress, Stop, skips and failures), the drop overlay, and the Edgeware import warnings. |
| `src/menu.rs` | The toolbar's Import and More menus. |
| `src/key_repeat.rs` | Held-arrow auto-repeat paced by the key, not the event queue. |
| `src/keep_awake.rs` | Holds off idle suspend during saves, compaction and imports. |
| `../media-gpui/` | Reusable media preview entity, image lifetime management and background decoding. |
| `scripts/ui-check.sh` | Runs the app headless and drives it. `--seed N` creates a draft with N synthetic files. |
| `build.rs` | Embeds the Windows icon. |
| `binaries/` | The avifenc sidecar, built by `deploy/*/build_avifenc_sidecar.*`. Not committed. Video and audio encode through the linked FFmpeg, in a `--encode-worker` child process; no ffmpeg programs ship. |
| `THIRD_PARTY_LICENSES.md`, `COPYING.LGPLv2.1` | Licences for the linked FFmpeg and its codec libraries and for the avifenc sidecar; the installers ship both. |

Design tokens, fonts, shared components and the async runtime (smol) come from `shared-gpui/`.

## How a view works

1. **Read** from `editor.read(cx).session()` in `render`: `session().media()` for files,
   `session().read(|conn| ...)` for anything else (`shared::behaviour::editor::*` queries).
2. **Redraw** by subscribing to the editor and calling `cx.notify()` when
   `changes.scopes` intersects the scopes the view shows. Changes arrive from any source (this view,
   another view, undo, redo, an import), so never update local state optimistically.
3. **Write** through `editor.update(cx, |editor, cx| editor.apply(cx, |session| session.foo(...)))`.
   `apply` reports failures in the toolbar and emits the change. One call is one undo entry.
4. **Text and numbers commit on Enter or when the field loses focus**, not per keystroke.
   Sliders commit on release. Escape cancels an edit in progress.

`views/library/tags.rs` is the reference implementation of all four.

## Adding an edit

1. Put the recorded write in `pack-editor-core/src/pack/ops/<track>.rs` as
   `pub fn x(connection: &Connection, ...) -> Result<T>`, going through `history::record*` or
   `pack::behaviour_edit_on` (see `ops::set_source_url`). `lw pack` can then use it too,
   through `PackEdit`.
2. Add a one-line method in `pack-editor-core/src/session/<track>.rs`:
   `self.write(WriteKind::Edit, |c| ops::<track>::x(c, ...))`.
3. Test it in `pack-editor-core/src/pack/tests/` (see `tests/session.rs`).

## Where the code is

Each area of the editor has a view, a session module and an ops module:

| Area | View | Model |
| --- | --- | --- |
| Shell and lifecycle | `app.rs`, `shell.rs`, `main.rs`, `editor.rs`, `imports.rs`, `views/pack/` | `session/lifecycle.rs`, `ops/lifecycle.rs` |
| Media library | `views/library/` | `session/library.rs`, `ops/library.rs` |
| Behaviour: content | `views/content/` | `session/content.rs`, `ops/content.rs` |
| Behaviour: timeline | `views/timeline/` | `session/timeline.rs`, `ops/timeline.rs` |
| Media previews | [`media-gpui/`](../media-gpui/README.md) | `MediaPackView::open_file_range` |

Components an area needs go in its own directory. Anything worth sharing gets promoted to
`shared-gpui` afterwards.

## What it does

- **Shell and lifecycle:** start screen, recent packs, new/open/recover a draft, the Edgeware
  importer, autosave (Ctrl+S commits at once), save as, close (a draft asks to save, keep or
  delete it), undo/redo, importing files and folders (menu, Ctrl+I / Ctrl+Shift+I, drag and
  drop) with progress and Stop, the window title, the update banner, and the Metadata (including
  the pack icon) and Modes views.
- **Media library:** a virtualised thumbnail grid (smooth at 10,000 files, bounded thumbnail
  memory), selection, filters and sort, the inspector, removal, the full-size viewer, and the
  Audio, Tags and Artists views. The viewer has the popup settings rail (frequency, size,
  placement frame, monitor, caption, video looping, sound and volume) and follows imports while
  it's open.
- **Content:** captions, prompts, notifications, web links, content groups, and the wallpaper
  and splash slots.
- **Timeline:** stages, the stage editor, transitions, per-stage content overrides, and the
  "Appears in" strip in the inspector and viewer.
- **Media slots** (`views/media_slot.rs`, used by Content and Timeline): thumbnail, choose from
  the pack, upload from disk, remove, and opening the file in the viewer.
- **Previews** (`media-gpui`): images, video and audio, opened paused, in Popups, Audio and All
  media. Selecting another file, closing the pane, leaving a media tab or changing packs
  releases playback and uploaded images. The editor reads bounded file handles from the model,
  including saved archives, rather than starting a media server.
- **Layout:** the sidebar and side panels are resizable (`ui::resizable_sidebar`), scrolling areas
  show scrollbars, and the import window can be dragged by its titlebar.

[`notes/`](notes/) holds each area's report from the November 2026 port
([lifecycle](notes/lifecycle.md), [library](notes/library.md), [content](notes/content.md),
[timeline](notes/timeline.md)). They are a snapshot, not kept up to date: what's still open is
under "Known caveats" below.

## Packaging

The installers build with `--features static-ffmpeg` against an LGPL-only FFmpeg with SVT-AV1,
Opus, dav1d and libwebp (`deploy/build_ffmpeg.sh` on Linux and macOS, vcpkg's static triplet on
Windows), as the engine does. Images encode through the avifenc sidecar, which
`shared::binaries::avifenc_dirs` finds in `binaries/` beside the shared core (Windows: the
install directory; Linux: `lib/lewdware/binaries`), in `../Resources/binaries` from the
executable (macOS), and, in debug builds, in this crate's `binaries/`.

- **Linux:** the `.deb`, `.rpm` and tarball (`deploy/linux/build_installer.sh`) install
  `bin/lewdware-pack-editor`, with `com.lewdware.pack-editor.desktop` and icons named after the
  app id.
- **macOS:** the `.pkg` (`deploy/macos/build_installer.sh`) installs `Lewdware Pack Editor.app`
  beside `Lewdware.app`, whose core it loads.
- **Windows:** `installer.iss` installs `lewdware-pack-editor.exe` with its own icon, Start menu
  entry and AppUserModelID.

The update check (`Root::check_for_update` in `app.rs`) asks the same manifest as the config app
(`docs/src/data/latest.json`, via `shared::updates`): one release, one manifest.

The Linux rpm was installed and used end to end in the
[2026-11-22 release pass](../deploy/vm/reports/release-pass-2026-11-22.md). The macOS and
Windows installers haven't been installed and checked yet.

## Known caveats

- **Native lifecycle checks:** Save, Save As, Discard changes, every file picker, real drops and
  slot uploads were exercised on Linux. Windows checks also cover Save, Save As, Discard, slot
  upload and a real Explorer drop. These use native dialogs and real imports, beyond the headless
  harness's debug hooks. See the [2026-11-11 test report](../deploy/vm/reports/gpui-flows-2026-11-11.md).
- **gpui-component's `InputEvent::Blur`** never fires for multi-line inputs and didn't for
  single-line ones headlessly. Save, Save As, Close and switching views emit
  `editor::CommitPending` first, and each view commits any field whose text differs from what's
  stored, focused or not. Other clicks elsewhere still rely on Blur or on the view next seeing
  the field unfocused. Ctrl+Z inside a focused field undoes the field's text, not the pack.
- **Bulk edits run on the UI thread**: tagging, removing or restricting a stage across a
  10,000-file pack blocks for 100-200 ms until `Editor` can run writes in the background.
- **Keyboard:** Tab/Shift+Tab walk every control and text field with a focus ring (see
  [`DESIGN.md`](../DESIGN.md)); dialogs trap Tab. The media grid is one tab stop (arrows, Space, Delete act
  on it while it has focus; the menu key or Shift+F10 opens the right-click menu). The toolbar
  menus and the context menu are driven like `ui::Select` (first row highlighted when opened by key,
  arrows/Home/End, Enter or Space, Escape, Tab closes); Ctrl+Shift+I imports a folder. Set
  `LEWDWARE_NO_FILE_PICKER=1` to make the import actions only log, for `ui-check.sh`. Not tab stops
  yet: the grid's individual tiles, the stage timeline's drag handles; and the one-off rows built here don't scroll into view when
  focused (the shared controls do).
- **Not verified end to end:** a held arrow key's pacing (the headless X server doesn't
  auto-repeat; `key_repeat.rs` is unit-tested), the 3 s linger of a clean import (unit-tested
  `ImportProgress::finished_cleanly`; the headless check has no media it can encode), and a stage
  wallpaper link's focus edge.
- **The placement frame's popup** draws the live preview, not a thumbnail, so a video plays in
  it, without its controls.
- **Icons are opt-in:** gpui-kit embeds only its own ~100 Lucide icons. Any other icon has to be
  listed in `shared-gpui/src/icons.rs`'s `ExtraIcons`, or it renders as nothing.
- **The window icon comes from the installers**, as with config-gpui: a `cargo run` build on
  Linux shows a generic icon.
- **A failed edit's message** stays in the toolbar until the next successful edit or until it's
  dismissed (its close button); that's deliberate, an error that vanished could be missed.
- **Worktrees sharing one `CARGO_TARGET_DIR`** can compile against each other's
  `pack-editor-core` (identical artifact hashes). Use separate target dirs, or
  `CARGO_INCREMENTAL=0` plus touching the crate roots.
