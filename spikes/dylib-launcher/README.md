# dylib-launcher spike

Throwaway spike: can Lewdware ship **one copy of its code** while the pack editor stays **its own
macOS app**? That means its own Dock icon, menu bar name, About panel and bundle ID.

## Why a dylib

macOS decides which app a process is from where its main executable lives. That covers the Dock,
the menu bar, Cmd-Tab, notifications and `NSBundle.mainBundle`. A single shared binary therefore
can't be two apps:

- **A stub `.app` that `exec`s the shared binary** becomes the shared binary's app.
- **A stub that spawns it as a child** gives you two Dock icons.
- **A symlink as `CFBundleExecutable`** is rejected by codesign.
- **One file hard-linked into both bundles** can't work either. The main executable carries an
  embedded signature that hashes its own bundle's Info.plist, and two bundle IDs mean two
  signatures.

So the code goes in a dylib, and every `.app` gets a tiny launcher of its own that loads it. Chrome
and Electron apps are built the same way.

```
Lewdware Spike.app/Contents/
  MacOS/lewdware                     launcher (375 KB): loads ../Frameworks/liblewdware_core.dylib
  Frameworks/liblewdware_core.dylib  all the code, exporting one C function: lewdware_main(role, argc, argv)
Lewdware Spike Pack Editor.app/Contents/
  MacOS/lewdware-pack-editor         the same launcher, renamed; the file name picks the role
```

The pack editor's launcher looks for the dylib in three places, in this order:

1. its own bundle;
2. a sibling `Lewdware Spike.app` in the same folder;
3. wherever LaunchServices says the main app's bundle ID is installed (`NSWorkspace`).

If none has it, the launcher shows an alert and exits.

The core opens a plain AppKit window rather than a gpui one. Identity is entirely AppKit's doing,
and the test VM has no Metal device for gpui to render with. It also starts a `--worker` child
from its own launcher, which stands in for the pack editor's encode workers.

## Run it

On macOS, from the repo root:

```sh
spikes/dylib-launcher/bundle.sh    # builds, assembles and ad-hoc signs both apps into ~/Applications
open ~/Applications/"Lewdware Spike.app" ~/Applications/"Lewdware Spike Pack Editor.app"
```

Each app writes what it found to `/tmp/lewdware-spike-<role>.txt`, and the worker writes
`/tmp/lewdware-spike-worker-<role>.txt`.

## Results: 2026-11-11, macOS 26.5.1 (Intel VM `macos-tahoe`), ad-hoc signed

Every check passed.

| Check | Result |
| --- | --- |
| Build and sign | Built without changes. `codesign --verify --deep --strict` passes for both bundles. |
| Pack editor process identity | `mainBundle` is `com.lewdware.spike.pack-editor`. Its code is loaded from `Lewdware Spike.app/Contents/Frameworks/liblewdware_core.dylib`, found as a sibling. |
| Menu bar | The pack editor shows **Lewdware Spike Pack Editor**, with About and Quit items under its own name. |
| Dock | Each app has a separate running icon, its own, with no extra icons. ([dock](results/dock.png)) |
| About panel | Shows the pack editor's name, version and icon. ([about](results/about-panel.png)) |
| LaunchServices | `lsappinfo` lists two distinct apps, with their own bundle IDs and paths. |
| Worker child | It reports the pack editor's bundle, but `lsappinfo find pid=…` is empty: it isn't registered as an app, so it gets no Dock icon. |
| Pack editor moved to another folder | The dylib is found through LaunchServices, and identity is unchanged. ([moved](results/editor-moved-launchservices.png)) |
| Main app removed and unregistered | The alert shows under the pack editor's icon. After OK, the process exits cleanly. ([alert](results/main-app-missing-alert.png)) |

[Pack editor window and menu bar](results/editor-window-and-menu-bar.png).

## Not covered

- **gpui inside the dylib.** gpui needs Metal, and the VM has none. The remaining gpui-specific
  questions are how its menus and app name read `mainBundle`, and how it finds assets through it.
  Both need a real Mac (or CI with a GPU). gpui uses ordinary AppKit underneath, so problems here
  would be lookup paths, not identity.
- **Developer ID signing with the hardened runtime.** Library validation then requires the dylib
  and both launchers to share a Team ID, which they would. Not tried, because the project currently
  ships ad-hoc signed.
- **App Translocation.** A quarantined app launched from Downloads runs from a randomized
  read-only path. That is covered by the LaunchServices fallback, which the "moved" case
  exercises, but not tested with a real quarantined download.
- **Windows and Linux.** The same layout (a `.dll`/`.so` plus launcher executables) is standard
  there, and not tested here.
