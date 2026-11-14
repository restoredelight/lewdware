//! The shared core: one dylib that every app's launcher loads (see `launcher.rs`).
//!
//! It opens a plain AppKit window rather than a gpui one: the question here is app identity, which
//! is all AppKit's doing, and the macOS test VM has no Metal device for gpui to render with. The
//! window lists what macOS thinks this process is, so one screenshot per app answers the spike.
//!
//! With `--worker` it instead stands in for the pack editor's encode workers: a non-GUI child
//! started from the app's own launcher, which must not grow a Dock icon of its own.

use std::ffi::{CStr, c_char, c_int};

/// The one entry point the launchers call. `role` picks which app this process is; `argv` is the
/// launcher's own.
#[unsafe(no_mangle)]
pub extern "C" fn lewdware_main(
    role: *const c_char,
    argc: c_int,
    argv: *const *const c_char,
) -> c_int {
    let role = unsafe { CStr::from_ptr(role) }.to_string_lossy().into_owned();
    let args: Vec<String> = (0..argc as usize)
        .map(|i| unsafe { CStr::from_ptr(*argv.add(i)) }.to_string_lossy().into_owned())
        .collect();

    // A panic must not unwind into the launcher's frames.
    std::panic::catch_unwind(|| run(&role, &args)).unwrap_or(101)
}

#[cfg(not(target_os = "macos"))]
fn run(_role: &str, _args: &[String]) -> c_int {
    eprintln!("This spike is macOS-only.");
    1
}

#[cfg(target_os = "macos")]
fn run(role: &str, args: &[String]) -> c_int {
    use objc2::{MainThreadMarker, MainThreadOnly, sel};
    use objc2_app_kit::{
        NSApplication, NSApplicationActivationPolicy, NSBackingStoreType, NSFont, NSMenu,
        NSMenuItem, NSTextField, NSWindow, NSWindowStyleMask,
    };
    use objc2_foundation::{NSPoint, NSRect, NSSize, NSString, ns_string};

    if args.iter().any(|arg| arg == "--worker") {
        let text = report(role, None);
        let _ = std::fs::write(format!("/tmp/lewdware-spike-worker-{role}.txt"), &text);
        // Stay up long enough to be looked at, then go.
        std::thread::sleep(std::time::Duration::from_secs(600));
        return 0;
    }

    let mtm = MainThreadMarker::new().expect("lewdware_main must run on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    app.setActivationPolicy(NSApplicationActivationPolicy::Regular);

    let worker = std::env::current_exe()
        .ok()
        .and_then(|exe| std::process::Command::new(exe).arg("--worker").spawn().ok());

    let text = report(role, worker.as_ref().map(|child| child.id()));
    let _ = std::fs::write(format!("/tmp/lewdware-spike-{role}.txt"), &text);
    let name = bundle_name().unwrap_or_else(|| "?".into());

    // The first menu's title in the menu bar is always the app's name as macOS knows it, whatever
    // the item says, so it is part of what this checks.
    let main_menu = NSMenu::new(mtm);
    let app_item = NSMenuItem::new(mtm);
    main_menu.addItem(&app_item);
    let app_menu = NSMenu::new(mtm);
    let about = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(&format!("About {name}")),
            Some(sel!(orderFrontStandardAboutPanel:)),
            ns_string!(""),
        )
    };
    app_menu.addItem(&about);
    app_menu.addItem(&NSMenuItem::separatorItem(mtm));
    let quit = unsafe {
        NSMenuItem::initWithTitle_action_keyEquivalent(
            NSMenuItem::alloc(mtm),
            &NSString::from_str(&format!("Quit {name}")),
            Some(sel!(terminate:)),
            ns_string!("q"),
        )
    };
    app_menu.addItem(&quit);
    app_item.setSubmenu(Some(&app_menu));
    app.setMainMenu(Some(&main_menu));

    let rect = NSRect::new(NSPoint::new(0.0, 0.0), NSSize::new(860.0, 320.0));
    let style = NSWindowStyleMask::Titled
        | NSWindowStyleMask::Closable
        | NSWindowStyleMask::Miniaturizable
        | NSWindowStyleMask::Resizable;
    let window = unsafe {
        NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            rect,
            style,
            NSBackingStoreType::Buffered,
            false,
        )
    };
    unsafe { window.setReleasedWhenClosed(false) };
    window.setTitle(&NSString::from_str(&format!("{name} ({role})")));

    let label = NSTextField::wrappingLabelWithString(&NSString::from_str(&text), mtm);
    label.setSelectable(true);
    label.setFont(NSFont::userFixedPitchFontOfSize(13.0).as_deref());
    window.setContentView(Some(&label));
    window.center();
    window.makeKeyAndOrderFront(None);

    #[allow(deprecated)]
    app.activateIgnoringOtherApps(true);
    app.run();
    0
}

/// What macOS and the process itself say this process is.
#[cfg(target_os = "macos")]
fn report(role: &str, worker: Option<u32>) -> String {
    use objc2_foundation::{NSBundle, NSProcessInfo};

    let bundle = NSBundle::mainBundle();
    let exe = std::env::current_exe().map(|exe| exe.display().to_string());
    let mut lines = vec![
        format!("role                    {role}"),
        format!("pid                     {}", std::process::id()),
        format!(
            "mainBundle id           {}",
            bundle.bundleIdentifier().map(|id| id.to_string()).unwrap_or_else(|| "(none)".into())
        ),
        format!("mainBundle name         {}", bundle_name().unwrap_or_else(|| "(none)".into())),
        format!("mainBundle path         {}", bundle.bundlePath()),
        format!("processName             {}", NSProcessInfo::processInfo().processName()),
        format!("current_exe             {}", exe.unwrap_or_else(|err| err.to_string())),
        format!("core dylib (dladdr)     {}", core_path()),
        format!(
            "core found via          {}",
            std::env::var("LEWDWARE_SPIKE_FOUND_VIA").unwrap_or_else(|_| "?".into())
        ),
    ];
    if let Some(pid) = worker {
        lines.push(format!("worker child pid        {pid}"));
    }
    lines.join("\n")
}

#[cfg(target_os = "macos")]
fn bundle_name() -> Option<String> {
    use objc2::rc::Retained;
    use objc2_foundation::{NSBundle, NSString, ns_string};

    let value = NSBundle::mainBundle().objectForInfoDictionaryKey(ns_string!("CFBundleName"))?;
    Retained::downcast::<NSString>(value).ok().map(|name| name.to_string())
}

/// The file this code was actually loaded from.
#[cfg(target_os = "macos")]
fn core_path() -> String {
    let mut info: libc::Dl_info = unsafe { std::mem::zeroed() };
    let found = unsafe { libc::dladdr(lewdware_main as *const libc::c_void, &mut info) };
    if found == 0 || info.dli_fname.is_null() {
        return "(unknown)".into();
    }
    unsafe { CStr::from_ptr(info.dli_fname) }.to_string_lossy().into_owned()
}
