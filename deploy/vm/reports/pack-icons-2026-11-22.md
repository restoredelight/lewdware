# Pack icons and file types — 2026-11-22

Steps 1–7 of `design/pack-icons.md` are implemented. Icon sources are still images only;
Windows thumbnail providers and macOS Quick Look extensions (steps 8–9) remain excluded.

## Verified

- Rust suites: shared (372 passed, 7 ignored), config (16 passed), shared-gpui (9 passed),
  editor core (261 passed, 3 ignored), lw (47 passed), supervisor (71 passed, 6 ignored).
  The supervisor suite also runs its isolated regression subprocesses. The single-instance
  test requires local sockets and passed outside the workspace sandbox.
- Real FFmpeg image/crop integration: PNG, ICO, centre/custom crop, smaller sources, and
  rejection of video including a video renamed to `.png` passed.
- Compile check of engine, config, editor, supervisor, CLI, thumbnailer and release core passed.
- Config on an isolated X display/network namespace: opening a pack at startup, handing a
  second pack to the existing instance, importing/selecting a `.lwmode`, and a scheduling
  row showing a pack picture and metadata title passed.
- Editor on an isolated X display: opening a pack via argv, image crop dialog, setting and
  saving the icon passed. The committed pack advanced to sequence 2 and contained identical
  3,050-byte icon data in its header range and SQLite metadata, decoding to 512×512 WebP.
- Linux: desktop entries validate, MIME database generation recognizes both types, and the
  portable installer preserves quoted commands and file placeholders when installed under
  a prefix containing spaces. Thumbnailer metadata is included in the portable install.
- Standalone thumbnailer: explicit icon and first-image fallback output correctly sized PNGs;
  a pack without a picture returns no thumbnail. A unit test confirms the explicit path
  works with an invalid SQLite index and the fallback uses an in-memory index. Fallback-order
  tests also confirm an unrelated video is skipped, while a recommended video can supply its
  existing thumbnail.
- Standalone thumbnailer ELF dependencies contain only libc, libm, libgcc_s and the loader.
  This requires building it separately from the workspace apps; Cargo feature unification
  otherwise pulls in FFmpeg. The Linux installer uses a separate invocation.
- Ubuntu 24.04: direct explicit/fallback thumbnail generation passed. The desktop recognizes
  `application/x-lewdware-pack` and its document icon name. Its default handler for both
  pack and mode MIME types is `com.lewdware.config.desktop`; no default override was needed.
- Windows 11: production Inno Setup script, registry declarations and real document ICOs
  compile with Inno 6.7.3. Binary payloads were substituted for this syntax check; this was
  not a full release build. A separate isolated installer using the production registry
  entries passed install/uninstall checks for both ProgIDs, quoted open/edit commands and
  decodable ICO files, and removed all its registrations afterward.
- Windows 11: `cargo check -p lewdware-supervisor` passed, checking the Windows tray branch.
  The initial broad app check was narrowed to one build job because the guest has 3 GiB RAM.

- macOS Tahoe: ran the production bundle helper with real `iconutil`; pack/mode ICNS files
  generated successfully. Config/editor/helper plists validate with `plutil`; owner/alternate
  ranks and exported/imported UTIs match the plan, and the helper claims no documents.

Screenshots: [evidence/pack-icons-2026-11-22](evidence/pack-icons-2026-11-22/).

## Validation limits

- Ubuntu's GNOME thumbnail factory fails before the thumbnailer executes:
  `bwrap: loopback: Failed RTM_NEWADDR: Operation not permitted`. A separate namespace probe
  also fails to establish a UID map. Direct generation works, but this guest does not establish
  successful Nautilus sandbox integration. No guest security settings were changed.
- GNOME's sandbox exposes `/usr` and the input/output files, rather than arbitrary user
  executable paths. A portable user installation's thumbnailer should not be assumed to work
  on GNOME; the system packages install it under `/usr/bin`. Other freedesktop hosts differ.
- Fedora Plasma document/default-handler checks, full release installer builds, native
  Windows config/editor UI, macOS GUI document-open events and notification visuals have not
  been exercised in this pass. Dolphin thumbnailing is deliberately out of scope.
