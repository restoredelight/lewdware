# shared

A library crate of code and types shared across the workspace.

Notable modules:

- `pack` / `db` — the `.lwpack` file format (header, index trailers, reading an index and
  committing a new one) and its embedded SQLite database, with its migrations. The layout and
  the reasons for it are in [`design/pack-storage.md`](../design/pack-storage.md).
- `behaviour` — the `behaviour.json` format that describes a pack/mode's content
  and the timeline (what plays, how often, transitions), the resolver the engine plays it
  through, and the queries the pack editor reads it with (`behaviour::editor`).
- `tags` — the reserved tag namespace the pack editor applies on the author's behalf.
- `mode` — the `.lwmode` file format (shared with `lw`): header, sources and metadata.
- `slug` — the identity strings pack names and mode ids share
  ([`design/identity.md`](../design/identity.md)).
- `lua/api.lua` — the canonical definition of the Lua mode API. The engine
  implements it, `lw mode types` writes the type stubs from it, and the docs site generates
  its reference page from it, so this file is the single source of truth for the API.
- `encode` — probing and encoding media for packs (AVIF images, AV1 + Opus video, Opus audio)
  through the linked FFmpeg and `avifenc`, run in an `--encode-worker` child process. Behind
  the `encode` feature, which only the pack editor, `lw pack` and the converter enable;
  `encode::info`/`hash` are always available.
- `binaries` — finding the other executables (engine, supervisor, config app) and the bundled
  avifenc, in development and in each installer's layout.
- `schedule` — pure schedule vocabulary and calculation (no I/O; the stateful
  schedule engine lives in `supervisor`).
- `user_config` — the user's Lewdware configuration.
- `ipc` — the IPC protocols used to talk to the supervisor daemon (`ipc::control`, used by the
  config app and `lw`) and between the supervisor and the engine (`ipc::engine`).
- `logging` — the log setup and records every process shares, which the config app's
  Diagnostics page and `lw mode dev` read.
- `updates` — the update check against the version manifest the website serves
  (`docs/src/data/latest.json`), used by the config app and the pack editor.
- `wallpaper` — getting, setting and restoring the desktop wallpaper.
- `theme` — the window themes popups are drawn in: the catalogue and what each is made of.
- `monitor` — monitor identity, reconciled between the engine and the config app,
  and the per-monitor region popups are confined to.
- `audio` — the audio-output-device protocol between the engine and the config app.
- `input_monitoring` — macOS's Input Monitoring permission, which the stop shortcut needs.
- `attribution` — best-effort artist/source extraction from media metadata,
  used to pre-fill the pack editor's attribution fields.
- `sync` — small async primitives (`sync::watch`) that the smol ecosystem doesn't provide.
