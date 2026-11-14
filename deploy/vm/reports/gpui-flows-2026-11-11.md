# gpui native-dialog and lifecycle checks — 2026-11-11

This run tests the gpui port, using synthetic media and disposable packs. The
older Tauri VM smoke tests do not establish coverage for these applications.

Evidence: [gpui-flows-2026-11-11](evidence/gpui-flows-2026-11-11/).
`source-sha256.json` records the starting working source (HEAD `91b7947` plus
uncommitted changes). Linux `cargo build -p lewdware-config -p
lewdware-pack-editor` passed before the UI checks. Windows uses the checkout
synced at the start of this run, not the baseline's old Tauri executables.

## Linux results

Native X11 testing used a private 1280×900 Xvfb desktop, private D-Bus with the
GTK desktop portal, temporary XDG configuration/data, and a private network
namespace. Unlike `ui-check.sh`, the real supervisor and sibling engine were
available. This covers native dialogs and real processes, but not a full
GNOME/KDE login, Wayland, or an installer. No debug import/drop hooks were used.

| Check | Result / evidence |
| --- | --- |
| Config pack picker | Passed; synthetic format-1 pack loaded, metadata displayed and path saved |
| Config mode picker | Passed; Theme gallery uploaded and selected |
| Launch | Passed; gallery windows appeared, config reported running |
| Stop | Passed; config Stop removed the windows and returned to stopped |
| Enable scheduling | Passed; config enabled it, actual supervisor status reported `schedule.enabled=true`, and `~/.config/autostart/Lewdware.desktop` was created for the supervisor |
| Per-rule pack picker | Passed; selected path persisted in the rule's `overrides.pack_path` |
| Disable scheduling / cleanup | Passed; supervisor reported disabled and autostart file was absent |
| Wallpaper restore image picker | Passed; selected image copied to temporary app data and configured as the restore image |
| Test sound | Passed through UI; button completed without an error, and output-monitor measurement detected peak 7182 and RMS 1310.49 in signed 16-bit samples. Only statistics were retained, not captured audio |
| Live update backend | Passed; a temporary probe imported the real backend module and called `updates::check()` against the production endpoint. For current version `0.0.2`, it completed successfully with `None` (no newer release). This does not exercise clicking an update banner |
| Editor first Save | Passed; native destination dialog created a valid archive |
| Editor toolbar Save with pending field | **Issue found**, see below |
| Editor Save shortcut | Passed; Ctrl+S committed the field and saved its value to the archive |
| Save As | Passed; native dialog created a second valid pack, and later changes affected that copy while the first archive remained unchanged |
| Discard changes | Passed; Cancel preserved an unsaved name, confirmation restored the saved name and clean state |
| Open pack picker | Passed; reopening the saved copy preserved media, mode and slot data |
| Import files picker | Passed; synthetic PNG imported and rendered |
| Import folder picker | Passed; folder image imported and rendered |
| Add mode picker | Passed; Theme gallery embedded; saved archive has one mode |
| Slot upload picker | Passed; new image imported directly into the wallpaper slot; archive stores `wallpaper=3`, referencing `picker-2.png` |
| Real external drag and drop | Passed; actual Dolphin drag of `picker-3.png` added media ID 4 and persisted in the archive |
| Edgeware ZIP picker | Passed; synthetic ZIP converted to a draft named “Synthetic Edgeware picker test” and imported its image |

The autostart library uses `HOME/.config/autostart`, ignoring `XDG_CONFIG_HOME`.
Consequently that one integration test created its entry in the host autostart
directory. Scheduling was disabled again through the test UI, and removal of
the entry was checked. The host's saved app configuration was not edited.

GTK filename completion interfered with fast character-by-character automated
typing on one import attempt, producing a nonexistent path and the expected
file-not-found error. Retrying by pasting the exact path succeeded. Folder
selection used the chooser's actual directory list.

Dolphin initially did not recognise the destination on the desktop without a
window manager. Setting the standard `WM_STATE` property on the editor window
allowed the normal XDND exchange. The second real drag displayed the drop
overlay and imported the file; no simulated application event was injected.

## Save issue

Reproduced on Linux and Windows, on an already saved pack:

1. Open Metadata and edit Name while it remains focused, without pressing Enter.
2. Click the toolbar Save button once.
3. The name commits to the editor, the dirty marker appears, and Save becomes
   enabled, but the archive still contains its previous name.
4. Ctrl+S then saves the edited name correctly.

`gpui-editor-save-pending-field.png` shows the state after the first click;
the archive was inspected with SQLite and still contained `Untitled Pack`.
After Ctrl+S it contained `GUI saved baseline`. This is a user-visible extra
click requirement when the only pending edit has not yet made the session dirty.
Application code was not changed during this test.

On Windows, the first click left the archive name as `Untitled Pack` while the
UI showed `Windows pending save check` and remained dirty. The second toolbar
click saved that name and returned to Saved. The collected archives also prove
that the wallpaper assignment and the real Explorer drop survived saving.

## Windows working-copy cleanup issue

Log review found three sharing violations (`os error 32`) from
`pack-editor-core/src/pack/mod.rs:1259`, in `MediaPack::drop`:

- 20:49:26, after Save As;
- 20:50:27, after Discard;
- 20:54:31, on normal editor close.

The UI and saved archives were correct, but removing the working-copy directory
failed. Source inspection shows `Drop` calling `remove_dir_all(&self.dir)` while
the struct still owns its SQLite pool and garbage collector. Open database
handles are a likely explanation for the Windows sharing violations; the exact
blocking handle was not identified. No data loss was observed.

A final read-only listing found remaining working directories containing
SQLite files while no editor process was running; see
`windows-working-copy-leftovers.txt`. Some later test processes were also
terminated for DLL staging, so the final directory count alone cannot be
attributed entirely to the three logged normal lifecycle failures.

The config also logged invalid-window-handle errors during the 20:56:57 Alt+F4
shutdown. Relaunch and the final all-current Launch/Stop passed. These shutdown
messages were retained for follow-up rather than treated as a session failure.

## macOS permission warning

Confirmed by source inspection: `config-gpui/src/backend/hardware.rs` implements
`input_monitoring_granted()` as unconditional `true`. Safety only renders the
permission warning when this function is false. Therefore the warning cannot
appear on macOS, including when Input Monitoring is denied. This run has not
tested a corrected prompt or a new macOS build.

## Build and test setup

The Windows config, editor, engine, supervisor and CLI all compiled. The first
interrupted build left corrupt `.rmeta`/PDB artifacts; affected dependency
crates were cleaned and compilation resumed with two jobs and durable logs.
Two obsolete baseline source files (`pack/ops.rs` and `session.rs`) conflicted
with their replacement module directories because `vmctl sync` preserves
deletions. They were moved to `C:\lw\gpui-stale-source-backup`, retaining a
recoverable copy. No source fix was needed.

The build script's final DLL copy encountered a file used by the running test
apps. After closing those test processes, copying the DLLs succeeded. A fresh
normal config launch and Launch/Stop then passed with the current binaries.
`windows-source-verification.json` verifies all 318 starting source hashes with
zero mismatches. Final executable hashes and build timestamps are in the
collected `gpui-artifacts.json`.

The viewer for the guest remains `remote-viewer spice://localhost:5931`.

The private Linux session was terminated after collecting evidence. Scheduling
was disabled and the autostart entry was absent at cleanup.

## Windows results

The current-source gpui config built successfully and launched visibly on
Windows 11, QXL, 1280×800, with 3 GiB guest RAM. The title-bar icon is present.
It was maximized for testing. Debug builds also open a console; that console
was minimized to keep controls visible.

| Check | Result |
| --- | --- |
| Native pack picker | Passed; `C:\lw\gpui-smoke.lwpack` loaded and persisted |
| Native mode picker / upload | Passed; `C:\lw\gpui-gallery.lwmode` was added to uploaded modes |
| Gallery Launch | Passed initially with baseline sibling backends, then passed again with the current builds: engine PID 7028 and supervisor PID 1360, started at 21:05:30 |
| Config Stop | Passed in both runs; gallery disappeared, engine exited, and config returned to stopped |
| Real scheduling activation | Passed; saved config enabled it, and `HKLM\Software\Microsoft\Windows\CurrentVersion\Run\Lewdware` contained the supervisor path |
| Scheduling disable | Passed; saved config disabled it and the HKLM Run value was absent |
| Audio device detection | Passed in the final normal desktop launch with the rebuilt engine; the actual WASAPI speaker appeared |
| Test sound | Passed through UI with the rebuilt engine; operation completed without an error. Windows output was not independently recorded |
| Editor launch | Passed, including embedded title-bar icon |
| First Save and Save As | Visible/data outcomes passed through native dialogs; working-copy cleanup logged a sharing violation after Save As |
| Discard changes | Visible/data outcome passed; working-copy cleanup logged a sharing violation |
| Toolbar Save with pending field | Same extra-click issue as Linux; independently verified against the archive |
| Slot upload | Passed; native image picker imported `picker-2.png` and persisted `wallpaper=1` |
| Real Explorer drop | Passed from the normally launched editor; drop overlay appeared, `picker-3.png` imported, thumbnails rendered, and both media files persisted |

The final Windows lifecycle run used all rebuilt binaries. The Linux lifecycle
result above used the host's sibling development binaries.
Windows native dialogs and UI transitions sometimes appeared substantially
later than an unchanged screenshot. Tests checked persisted data and processes
as well as the visible state.

The first audio probes timed out in the original elevated/mixed-build setup.
Direct engine invocations returned the device list in 420 ms, or 186 ms with
stdout/stderr captured. The final normal launch with the rebuilt engine passed
audio detection and Test sound. Because both launch context and engine changed,
this does not isolate the cause of the initial timeout; it was not reproduced
in the final setup.

The VM task helper launched the first editor elevated. Explorer could not drop
into that instance. Relaunching through Win+R at the desktop's normal privilege
level allowed the real drop. This distinction matters when repeating the test;
the elevated failed drop is not an application regression.

At 1280×800, the editor's initial 1200×800 window partly clipped its title bar.
Maximizing it made all controls usable. gpui also logged a missing DXGI debug
SDK interface, then successfully used the Microsoft Basic Render Driver with
Direct3D 11.1; rendering and interaction continued.

Other workspace work changed source files during this run. Those later changes
were not synced into the running Windows build. The saved starting hashes
identify the source used for this test pass; results must not be attributed to
subsequent editor/import changes without rebuilding and rerunning.

Final state: Windows VM running for the viewer, config stopped, engine absent,
scheduling disabled and the autostart value removed. The Linux private test
session and build-log viewer were terminated. No installer, real Wayland, or
macOS runtime pass is claimed.
