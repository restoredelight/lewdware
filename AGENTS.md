# AGENTS.md

## What Lewdware is

A scriptable pseudo-malware desktop app: it spawns popup windows with images,
videos, prompts and choices, plays audio, opens links, and sets the wallpaper.
Behaviour is driven by **packs** (the media: images/videos/audio, `.lwpack`) and
**modes** (Lua scripts that decide what happens). See the root
[`README.md`](README.md) for the full overview, goals, and getting-started steps.

## Layout

A Cargo workspace of Rust crates, including two gpui desktop apps, plus an Astro
docs site.

| Path | What it is | README |
| --- | --- | --- |
| `lewdware/` | The engine (package `lewdware`, binary `lewdware-engine`): spawns/renders windows, plays media, runs the mode. Rust (`winit`, `wgpu`/`softbuffer`, ffmpeg). Never launched directly. | [link](lewdware/README.md) |
| `config-gpui/` | The user-facing app (package `lewdware-config`, binary `lewdware`): configure the engine, pick pack/mode, launch/stop, updates. gpui. | [link](config-gpui/README.md) |
| `pack-editor-gpui/` | GUI for creating/editing packs (package/binary `lewdware-pack-editor`); encodes media with the linked ffmpeg. gpui. Its own app, shipped in the same installers. | [link](pack-editor-gpui/README.md) |
| `pack-editor-core/` | The pack editor's model: editing sessions, undo, import pipelines. No UI. Also used by `lw pack`. | [link](pack-editor-core/README.md) |
| `shared-gpui/` | Design tokens, fonts and components shared by the two gpui apps. | — |
| `media-gpui/` | The pack editor's media previews (ffmpeg decode, gpui images). | [link](media-gpui/README.md) |
| `lw/` | CLI for creating/building modes (`lw mode`) and editing packs (`lw pack`). | [link](lw/README.md) |
| `supervisor/` | Background daemon owning session lifecycle, scheduling, tray, stop shortcut, wallpaper. Config talks to it; it spawns the engine. | [link](supervisor/README.md) |
| `core/` | Release builds only: the engine, supervisor, config app, pack editor and `lw` in one shared library (`lewdware_core`), so the code and the static ffmpeg are on disk once. | — |
| `launcher/` | Release builds only: the small per-app executables that load `core/` and run their app in it. Installers rename `launcher-<app>` to the app's name. | — |
| `shared/` | Library crate shared by all of the above: pack format, `behaviour.json`, the Lua API (`lua/api.lua`), media encoding, config, IPC, scheduling, wallpaper. | [link](shared/README.md) |
| `converter/` | Converts Edgeware/Edgeware++ packs into `.lwpack` pieces. Used by the pack editor. | [link](converter/README.md) |
| `thumbnailer/` | Freedesktop thumbnailer for `.lwpack` files. Built separately from the apps (no FFmpeg). | [link](thumbnailer/README.md) |
| `docs/` | The website (<https://lewdware.net>), Astro + Starlight. Hosts the Lua API reference and version manifests. | [link](docs/README.md) |
| `default-modes/` | The modes bundled with Lewdware by default (Sandbox, Timeline). | — |
| `dev-modes/` | Modes used to exercise the engine during development; not shipped. | [link](dev-modes/README.md) |
| `deploy/` | Bundling/distribution scripts (driven by `.github/workflows/build.yml`), and `deploy/vm/`, the harness for testing on other OSes in local VMs. | [link](deploy/vm/README.md) |
| `spikes/` | Throwaway experiments kept for their measurements (`video-gpui`, `dylib-launcher`). | — |
| `DESIGN.md` | The UI style guide for both gpui apps. | see below |
| `design/` | Design notes and plans (`design/*.md`). Gitignored: local only, so may be missing in a fresh clone. | — |

## How it fits together

`config` (or `lw`) asks the **supervisor** daemon to run a session; the supervisor
spawns the **engine**, which loads the selected **pack** and **mode** and does the
actual window-spawning. `config`, `pack-editor`, `lw`, and the supervisor all share
types and logic through the **shared** crate.

## Tooling & commands

- **Rust:** one Cargo workspace (`Cargo.toml` at the root). Build/run crates with
  `cargo run -p <crate>` (e.g. `cargo run -p lewdware`, `cargo run -p lw -- <cmd>`).
- Run the apps with `cargo run -p lewdware-config` and `cargo run -p lewdware-pack-editor`.
  On Linux they need the xkbcommon-x11 dev headers. Each app has a headless UI harness,
  `scripts/ui-check.sh` (see its README).
- **JS:** use **pnpm**, not npm. Run the docs site with `pnpm dev` from `docs/`.
- First-time setup (FFmpeg libraries and avifenc, building the default modes) is in the root
  README's "Getting started".

## Conventions

- **Doing UI work in `config-gpui/` or `pack-editor-gpui/`?** Read
  [`DESIGN.md`](DESIGN.md) first.
- **Never enable zbus's `tokio` feature** anywhere in the workspace; it crashes the gpui apps
  at startup. See `config-gpui/README.md`, "Build".
- **Running `lw` or the apps against real files?** Point `XDG_CONFIG_HOME` and `XDG_DATA_HOME`
  at a scratch directory first, so a test can't overwrite the user's own config.
