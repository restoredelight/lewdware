# Batched frame submission — VM checks, 2026-11-14

Tests the engine change that draws every due window in `about_to_wait` and submits all their
frames together (`FrameBatch`), with redraw requests going through one flag-and-wake mechanism on
every platform. Source: HEAD `b14a8b4`/`3ec7eb2` plus the uncommitted batching change. Each guest
also ran the committed engine (HEAD, per-window submits) as a control for anything that looked
wrong.

Evidence: [frame-batching-2026-11-14](evidence/frame-batching-2026-11-14/).

## Builds

- **Linux:** engine built in `localhost/lewdware-vm-builder:ubuntu24` (glibc 2.39) against a static
  FFmpeg from `deploy/build_ffmpeg.sh` (`--features static-ffmpeg`, prefix cached at
  `~/.cache/lewdware-vm-build/cache/ffmpeg-static-ubuntu24`). The builder lacks `libva-dev` and
  `libdrm-dev`; they were installed per run. Dynamic deps: libc, libm, libgcc_s, libz, libasound,
  libva, libva-drm, libdrm.
- **Windows:** native debug build in the guest (`win-build.ps1 -Targets engine`). The first attempt
  died partway with the default job count in 3 GB; `CARGO_BUILD_JOBS=2` worked after deleting a
  half-written `tokio_macros` PDB (`LNK1207: incompatible PDB format`).

Both engines ran from a wrapper writing an isolated config (Linux) or the guest's own
`%APPDATA%\lewdware\config.json` (Windows, reset afterwards); no supervisor or config app.

## Debian 13 Xfce (X11), lavapipe Vulkan — GPU path

| Check | Result |
| --- | --- |
| Theme gallery, 16 egui dialogs | Passed; all render |
| Hover close button (fluent/light) | Passed; turns red |
| Click **Other** | Passed; label "pressed other" |
| Close one dialog | Passed |
| Type into a field + Enter | **Failed on both engines** (control too): the field never takes focus. Pre-existing; matches the Ubuntu 2026-11-08 finding (popups are dock-type windows) |
| Render check: fade, move, video, Lua-driven label, button | Passed; fade and move animate, label ticks, two clicks logged as two presses |
| 16 looping videos | Passed; all keep playing. CPU 283–291% (new) vs 265–270% (control) with 4 vCPUs near saturation and no frame counter in this build, so not a like-for-like speed comparison |

## Windows 11, no Vulkan driver (wgpu on D3D12)

| Check | Result |
| --- | --- |
| Theme gallery: hover, **Other**, type + Enter, close | Passed |
| Close a dialog's header after typing into another dialog | **Fails on both engines**: the first-hovered dialog's header stops responding to hover and close, its content still works. Pre-existing |
| Render check | Passed, as on Linux |
| 16 looping videos, first version (one command encoder for the whole batch) | **Failed**: `GraphicsCommandList::close failed: The parameter is incorrect. (0x80070057)`, then `Error rendering window: Validation error` on every frame; windows stayed black |
| 16 looping videos, fixed (one command buffer per window, one shared submit) | Passed; no render errors, all playing, CPU in line with the control |
| AV1 videos (`video-bench.lwpack`) | Neither engine plays them: `Error decoding video: Function not implemented`. The guest's vcpkg FFmpeg has no AV1 software decoder; H.264 packs play |

## Host (Fedora, Intel Iris Xe), after the fix

| Windows | Frames shown/s, per-window submits → batched | Main thread |
| --- | --- | --- |
| 16 with audio | 480 → 480 | 26% → 24% |
| 64 muted | 1920 → 1925 | 94% → 73% |
| 64 with audio | 1925 → 1932 | 95% → 65% |
| 80 muted | 1884 → 2403 (of 2400) | 98% → 95% |
| 96 muted | 1741 → 2875 (of 2880) | saturated both |

Headless sway on the host: stop it with `swaymsg exit`. SIGTERM makes sway 1.12 abort in
`wlr_seat_destroy`, and the stale X lock it leaves moves the next Xwayland to another display.
A run started right after a 96-window run can fail to connect while the X server is still
tearing down; pause between heavy runs.

Both VMs were shut down and reset (`vm-storage reset --discard`) afterwards.
