# Lewdware

Lewdware is a scriptable pseudo-malware desktop app. It is able to spawn popup
windows containing images, videos, prompts and choices; play audio; open links;
and set the user's wallpaper.

Developers can create experiences for users using packs and modes. Packs change
the content (images, videos and audio) that the main app shows. Modes change
the behaviour of lewdware using Lua scripts. Modes can be embedded inside
packs, to provide a full experience, or distributed separately. Similarly,
packs don't necessarily require modes either, and lewdware provides a default
set of modes.

## Structure

Lewdware is a Cargo workspace. The apps:

- `lewdware/` is the main "engine" - it reads the user's config, loads the
  current pack and mode, and does all the window spawning, audio playing, etc.
  Users never run it directly: the supervisor spawns it.
- `config-gpui/` is how users configure and launch the Lewdware engine. When a
  user launches "Lewdware" the application, this is what they launch. It is
  written in Rust with [gpui](https://gpui.rs).
- `pack-editor-gpui/` is a GUI tool for editing packs, also written with gpui.
  It encodes images, videos and audio in-process through the linked FFmpeg
  libraries (images through `avifenc`).
- `lw/` is a CLI tool for creating, editing and building modes, and for editing
  packs from the command line and from scripts.
- `supervisor/` is a background daemon that owns session lifecycle, scheduling,
  the tray icon, the stop shortcut and the wallpaper.

And the libraries and tools behind them:

- `shared/` holds what the apps share: the pack format, `behaviour.json`, the Lua
  mode API, media encoding, config, IPC, scheduling and wallpaper handling.
- `pack-editor-core/` is the pack editor's model (editing sessions, undo, import),
  with no UI; `lw pack` uses it too.
- `shared-gpui/` and `media-gpui/` are the gpui apps' shared design tokens and
  components, and the pack editor's media previews.
- `converter/` converts Edgeware/Edgeware++ packs for the pack editor's importer.
- `thumbnailer/` makes freedesktop thumbnails for `.lwpack` files.

`deploy/` contains scripts for bundling and distributing the tools (done in
`.github/workflows/build.yml`). Everything is distributed together, one installer
per platform. In releases the engine, supervisor, config app, pack editor and
`lw` are built into one shared library (`core/`), which a small executable per
app loads (`launcher/`), so their code is on disk once; the pack editor is still
an app of its own. `deploy/vm/` is the harness for testing builds on Windows,
macOS and other Linux desktops in local VMs.

`docs/` contains the code for the [website](https://lewdware.net), written in
Astro and Starlight, and hosted on Cloudflare. The Lua mode API is defined in
`shared/src/lua/api.lua` (the website generates its reference page from it), and
the mode `config.jsonc` schema is `docs/src/data/config.schema.json`.

`default-modes/` contains the code for the modes included by default in
Lewdware (Sandbox and Timeline). `dev-modes/` contains modes for exercising the
engine during development, which aren't shipped.

The UI style guide for both gpui apps is [`DESIGN.md`](DESIGN.md).

## Goals

Lewdware aims, as much as possible, to be:

- Fast - the lewdware engine is written in Rust, using winit and
  wgpu/softbuffer rather than a GUI framework, making it very fast, not too
  memory intensive, and able to handle spawning hundreds of windows at once.
  Video/audio decoding is done using ffmpeg - we use hardware decoding when
  available, and use zero-copy APIs when we can (see
  `lewdware/src/zero_copy/`).
- Small - we make an effort to reduce file size, especially of pack files.
  The pack editor compresses all media files, significantly reducing file size.
- Easy to use - we compile and distribute Lewdware as a platform-native
  installer for Windows, macOS and Linux. We notify users if an update is
  available.

## Getting started

You will need to install Rust and Cargo, and have dav1d and ffmpeg libraries
installed. (This is just for local development - official release builds of
the engine vendor their own FFmpeg instead; see [License](#license) below.)

On Linux, the gpui apps also need the xkbcommon-x11 development headers
(`libxkbcommon-x11-devel` on Fedora, `libxkbcommon-x11-dev` on Debian/Ubuntu).

The pack editor encodes video and audio through the linked FFmpeg libraries,
which for local development need the SVT-AV1, Opus and libwebp encoders (most
distro FFmpeg builds have all three). Images still go through `avifenc`
(`libavif-bin` on Debian/Ubuntu, `libavif-tools` on Fedora), found on `PATH` or
as the `lewdware-avifenc` sidecar in `pack-editor-gpui/binaries/`.

The engine, the config app and `shared`'s test suite all embed the built default
modes, so they have to be built first -- once per mode project:

```bash
for mode in sandbox timeline; do
  (cd "default-modes/$mode" && cargo run -p lw -- mode build --builtin)
done
```

Once those are built, you should be able to run the apps.

To run the lewdware engine on its own (normally the supervisor spawns it):

```bash
cargo run -p lewdware
```

To run the supervisor's diagnostic CLI (`status`, `start`, ...):

```bash
cargo run -p lewdware-supervisor -- <subcommand>
```

To run the config app:

```bash
cargo run -p lewdware-config
```

To run the pack editor:

```bash
cargo run -p lewdware-pack-editor
```

To run `lw`:

```bash
cargo run -p lw -- <subcommand>
```

Development builds use `line-tables-only` debug information to reduce build
storage while keeping file names and line numbers in backtraces. Incremental
compilation stays enabled for faster rebuilds. For debugging that needs local
variables and types, use `CARGO_PROFILE_DEV_DEBUG=2 cargo build -p <crate>`
(or set `CARGO_PROFILE_DEV_DEBUG=2` in your shell before building).

## More information

- [`lewdware/README.md`](lewdware/README.md)
- [`config-gpui/README.md`](config-gpui/README.md)
- [`pack-editor-gpui/README.md`](pack-editor-gpui/README.md)
- [`lw/README.md`](lw/README.md)
- [`supervisor/README.md`](supervisor/README.md)
- [`shared/README.md`](shared/README.md)
- [`pack-editor-core/README.md`](pack-editor-core/README.md)
- [`media-gpui/README.md`](media-gpui/README.md)
- [`converter/README.md`](converter/README.md)
- [`thumbnailer/README.md`](thumbnailer/README.md)
- [`dev-modes/README.md`](dev-modes/README.md)
- [`deploy/vm/README.md`](deploy/vm/README.md)
- [`docs/README.md`](docs/README.md)
- [`DESIGN.md`](DESIGN.md)

## License

All of Lewdware's own source code is licensed under the MIT License (see
[`LICENSE`](LICENSE)). That covers everything you write or change in this
repository.

Release builds statically link an LGPL-only build of FFmpeg (no
`--enable-gpl`, `--enable-version3` or `--enable-nonfree`) with permissively
licensed codec libraries, and ship the `avifenc` binary beside the apps. The
details, and what LGPL's relinking terms mean here, are in
[`lewdware/THIRD_PARTY_LICENSES.md`](lewdware/THIRD_PARTY_LICENSES.md) and
[`pack-editor-gpui/THIRD_PARTY_LICENSES.md`](pack-editor-gpui/THIRD_PARTY_LICENSES.md).
