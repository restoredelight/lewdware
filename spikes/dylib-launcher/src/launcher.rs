//! The per-app launcher: find the shared core dylib, load it, and hand over to it.
//!
//! macOS decides which app a process *is* (Dock icon, menu bar name, Cmd-Tab, notifications,
//! `NSBundle.mainBundle`) from where its main executable lives. So each `.app` gets its own copy
//! of this small executable, and the code they share lives once, in the dylib.
//!
//! The role is the executable's own file name, so one build serves every bundle.

#[cfg(target_os = "macos")]
fn main() {
    use std::ffi::{CString, c_char, c_int};

    let exe = std::env::current_exe().expect("no current_exe");
    let role = match exe.file_name().and_then(|name| name.to_str()) {
        Some("lewdware-pack-editor") => "pack-editor",
        _ => "config",
    };

    let Some((core, found_via)) = find_core(&exe) else {
        no_core_alert();
        std::process::exit(1);
    };

    // Shown in the window, so a screenshot says which lookup won.
    // Safety: single-threaded at this point.
    unsafe {
        std::env::set_var("LEWDWARE_SPIKE_CORE", &core);
        std::env::set_var("LEWDWARE_SPIKE_FOUND_VIA", found_via);
    }

    let args: Vec<CString> = std::env::args()
        .map(|arg| CString::new(arg).expect("NUL in argument"))
        .collect();
    let argv: Vec<*const c_char> = args.iter().map(|arg| arg.as_ptr()).collect();
    let role = CString::new(role).unwrap();

    type Main = unsafe extern "C" fn(*const c_char, c_int, *const *const c_char) -> c_int;
    let code = unsafe {
        let library = libloading::Library::new(&core)
            .unwrap_or_else(|err| panic!("loading {}: {err}", core.display()));
        let main: libloading::Symbol<Main> =
            library.get(b"lewdware_main\0").expect("no lewdware_main");
        let code = main(role.as_ptr(), argv.len() as c_int, argv.as_ptr());
        // Never unload: AppKit keeps pointers into the dylib's classes until exit.
        std::mem::forget(library);
        code
    };
    std::process::exit(code);
}

#[cfg(target_os = "macos")]
const CORE: &str = "Contents/Frameworks/liblewdware_core.dylib";
#[cfg(target_os = "macos")]
const MAIN_APP: &str = "Lewdware Spike.app";
#[cfg(target_os = "macos")]
const MAIN_BUNDLE_ID: &str = "com.lewdware.spike";

/// The core, and which lookup found it. In order:
/// 1. this app's own Frameworks (the main app),
/// 2. a sibling main app in the same folder (both installed side by side in /Applications),
/// 3. wherever LaunchServices says the main app is (moved apps, App Translocation).
#[cfg(target_os = "macos")]
fn find_core(exe: &std::path::Path) -> Option<(std::path::PathBuf, &'static str)> {
    // exe = X.app/Contents/MacOS/name
    let bundle = exe.parent()?.parent()?.parent()?;

    let own = bundle.join(CORE);
    if own.is_file() {
        return Some((own, "own bundle"));
    }

    let sibling = bundle.parent()?.join(MAIN_APP).join(CORE);
    if sibling.is_file() {
        return Some((sibling, "sibling app"));
    }

    use objc2_app_kit::NSWorkspace;
    use objc2_foundation::NSString;
    let url = NSWorkspace::sharedWorkspace()
        .URLForApplicationWithBundleIdentifier(&NSString::from_str(MAIN_BUNDLE_ID))?;
    let path = std::path::PathBuf::from(url.path()?.to_string()).join(CORE);
    path.is_file().then_some((path, "LaunchServices"))
}

#[cfg(target_os = "macos")]
fn no_core_alert() {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSAlert, NSApplication, NSApplicationActivationPolicy};
    use objc2_foundation::NSString;

    let mtm = MainThreadMarker::new().expect("not on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    let alert = NSAlert::new(mtm);
    alert.setMessageText(&NSString::from_str("Lewdware isn't installed"));
    alert.setInformativeText(&NSString::from_str(
        "The pack editor needs the main Lewdware app. Install it, then open the pack editor again.",
    ));
    alert.runModal();
}

#[cfg(not(target_os = "macos"))]
fn main() {
    eprintln!("This spike is macOS-only.");
}
