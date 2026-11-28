# dev-modes

Modes that exist to exercise the engine during development. **Not shipped** — unlike
[`default-modes/`](../default-modes), nothing here is embedded in the engine binary or offered to
users, so these are free to be as narrow and as ugly as the job needs.

Run one with `lw mode dev` from its own directory:

```bash
cd dev-modes/theme-gallery
cargo run -p lw -- mode dev
```

That builds the mode, asks the supervisor to run it (starting the supervisor if needed), and
rebuilds/restarts on every file change, with the session's logs in the terminal. `Shift+Escape`
(the default stop shortcut) ends the session.

| Mode | What it is for |
| --- | --- |
| `theme-gallery` | Every named window theme, laid out in a grid, so the catalogue can be compared side by side. See [`design/window-themes.md`](../design/window-themes.md). |
| `audio-stress` | One track played many times at once, to measure what limits simultaneous audio. |
| `wallpaper-test` | Scripted wallpaper set/reset/exit scenarios, run against the synthetic pack from `deploy/vm/make-wallpaper-pack.py`, to check that the supervisor restores the original wallpaper. |
| `video-stress` | A fixed number of looping, muted video popups, to measure the steady-state cost of video playback (e.g. one codec against another). |
| `z-index` | Overlapping windows with different `z_index` values, changed on a timer and by buttons, to check stacking (and that clicks don't break it) on a real desktop. The Crowd option swaps them for up to 400 grey windows (darker = higher; not closeable, so random clicks keep them all) for checking many at once. |
| `layers` | Layers (`design/layers.md`) on every window type: a captioned, tinted image with a speech bubble, restacking squares, a pulsing stamp (chained fades), a sliding image sticker (chained moves) and an image slammed on every few seconds that fades in and slides off; the same layers on a larger copy, to check they scale with the image; badges on a text popup and a dialog. The Crowd option opens that many captioned image popups, to measure the cost. |
