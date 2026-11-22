# shared

A library crate of code and types shared across the workspace.

Notable modules:

- `pack` / `db` — the `.lwpack` file format (header, index trailers, reading an index and
  committing a new one) and its embedded SQLite database. The layout and the reasons for it are
  in [`design/pack-storage.md`](../design/pack-storage.md).
- `behaviour` — the `behaviour.json` format that describes a pack/mode's content
  and the timeline (what plays, how often, transitions).
- `mode` — the mode file format (shared with `lw`).
- `lua/api.lua` — the canonical definition of the Lua mode API. The engine
  implements it and the docs site generates its reference page from it, so this
  file is the single source of truth for the API.
- `schedule` — pure schedule vocabulary and calculation (no I/O; the stateful
  schedule engine lives in `supervisor`).
- `user_config` — the user's Lewdware configuration.
- `ipc` — the IPC protocols used to talk to the supervisor daemon.
- `wallpaper` — getting, setting and restoring the desktop wallpaper.
- `encode` — shared media-encoding helpers.
- `monitor` — monitor identity, reconciled between the engine and the config app,
  and the per-monitor region popups are confined to.
- `attribution` — best-effort artist/source extraction from media metadata,
  used to pre-fill the pack editor's attribution fields.
