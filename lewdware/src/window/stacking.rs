//! Restacking popups relative to each other.
//!
//! No platform has a numeric z-index for top-level windows, but each can put one window directly
//! above or below another. Two primitives are enough to keep any order: [`raise`] puts a window on
//! top of its layer, and [`place_below`] slots it in directly under a sibling. Every popup is in
//! the same always-on-top layer (see `pool.rs`), so "on top" here means on top of the other
//! popups, not above fullscreen apps or system overlays.
//!
//! This module only depends on `winit` and the platform crates, so the stacking probe used to
//! check window manager behaviour can include it directly.

use winit::window::Window;

/// Put `window` above every other window in its layer, without focusing it.
pub fn raise(window: &Window) {
    imp::raise(window);
}

/// Put `window` directly below `sibling`, without focusing either.
pub fn place_below(window: &Window, sibling: &Window) {
    imp::place_below(window, sibling);
}

/// Stop the window system restacking `window` by itself (when it's clicked, say), where the
/// platform allows it. Only [`raise`] and [`place_below`] move it after this. Call once, right
/// after creating the window.
///
/// Windows only: there the engine sees every restack before it happens and can veto it. An X11
/// window manager restacks without asking the client, and macOS orders a clicked window to the
/// front of its level itself, so elsewhere this does nothing and the engine puts the order back
/// afterwards instead (`StackOrder::raised_by_system`).
pub fn lock(window: &Window) {
    imp::lock(window);
}

#[cfg(target_os = "linux")]
pub use imp::{place_above, watch};

#[cfg(target_os = "linux")]
mod imp {
    //! X11 only: the engine always runs on X11 or XWayland (see `lib.rs`).
    //!
    //! The window manager decides stacking: our requests are redirected to it. ICCCM's
    //! `XReconfigureWMWindow` is the way to ask for "directly below that window". It tries
    //! `XConfigureWindow` and, when a reparenting WM (xfwm4) has put the windows in frames so the
    //! two are no longer siblings, sends the WM a synthetic `ConfigureRequest` instead. A bare
    //! `XConfigureWindow` there fails with `BadMatch`, which winit then reports as the failure of
    //! the *next* window it creates.
    //!
    //! EWMH's `_NET_RESTACK_WINDOW` is available behind `LEWDWARE_X11_RESTACK=ewmh`, for
    //! comparison: KWin honours it, xfwm4 ignores it, and Mutter applies it wrongly.
    //!
    //! Mutter ignores a stacking request from a window whose `_NET_WM_USER_TIME` is older than
    //! the active window's, when that belongs to another application (focus-stealing prevention;
    //! for a raise it also marks the window as demanding attention). Popups are docks, never
    //! focused, so their user time never moves on by itself, and after a click anywhere else
    //! every restack would be dropped. So each request first sets the window's user time to the
    //! server's current time ([`touch_user_time`]).

    use std::sync::Mutex;

    use std::sync::OnceLock;

    use winit::raw_window_handle::{
        HasDisplayHandle, HasWindowHandle, RawDisplayHandle, RawWindowHandle,
    };
    use winit::window::Window;
    use x11_dl::xlib;

    fn xlib() -> Option<&'static xlib::Xlib> {
        static XLIB: OnceLock<Option<xlib::Xlib>> = OnceLock::new();
        XLIB.get_or_init(|| xlib::Xlib::open().ok()).as_ref()
    }

    fn handles(window: &Window) -> Option<(*mut xlib::Display, xlib::Window)> {
        let (Ok(wh), Ok(dh)) = (window.window_handle(), window.display_handle()) else {
            return None;
        };
        let (RawWindowHandle::Xlib(win), RawDisplayHandle::Xlib(dpy)) = (wh.as_raw(), dh.as_raw())
        else {
            return None;
        };
        Some((dpy.display?.as_ptr().cast(), win.window))
    }

    #[derive(Clone, Copy, PartialEq, Eq, Debug)]
    enum Method {
        Configure,
        Ewmh,
    }

    /// Which request to restack with. Decided once: the WM doesn't change under a session.
    fn method(xlib: &xlib::Xlib, display: *mut xlib::Display) -> Method {
        static METHOD: OnceLock<Method> = OnceLock::new();
        *METHOD.get_or_init(|| {
            let method = match std::env::var("LEWDWARE_X11_RESTACK").as_deref() {
                Ok("ewmh") if unsafe { wm_supports_restack(xlib, display) } => Method::Ewmh,
                _ => Method::Configure,
            };
            tracing::debug!("X11 restacking via {method:?}");
            method
        })
    }

    unsafe fn atom(xlib: &xlib::Xlib, display: *mut xlib::Display, name: &[u8]) -> xlib::Atom {
        unsafe { (xlib.XInternAtom)(display, name.as_ptr().cast(), xlib::False) }
    }

    unsafe fn wm_supports_restack(xlib: &xlib::Xlib, display: *mut xlib::Display) -> bool {
        unsafe {
            let supported = atom(xlib, display, b"_NET_SUPPORTED\0");
            let restack = atom(xlib, display, b"_NET_RESTACK_WINDOW\0");
            let root = (xlib.XDefaultRootWindow)(display);

            let mut actual_type = 0;
            let mut actual_format = 0;
            let mut count = 0;
            let mut remaining = 0;
            let mut data: *mut u8 = std::ptr::null_mut();
            let status = (xlib.XGetWindowProperty)(
                display,
                root,
                supported,
                0,
                4096,
                xlib::False,
                xlib::XA_ATOM,
                &mut actual_type,
                &mut actual_format,
                &mut count,
                &mut remaining,
                &mut data,
            );
            if status != xlib::Success as i32 || data.is_null() {
                return false;
            }
            // Format-32 properties come back as an array of C longs.
            let atoms =
                std::slice::from_raw_parts(data.cast::<std::ffi::c_ulong>(), count as usize);
            let found = actual_format == 32 && atoms.contains(&restack);
            (xlib.XFree)(data.cast());
            found
        }
    }

    pub fn raise(window: &Window) {
        let (Some(xlib), Some((display, win))) = (xlib(), handles(window)) else {
            return;
        };
        // `XRaiseWindow` restacks without unmapping, so it avoids the KWin strut relayout that
        // `XMapWindow`/`XUnmapWindow` trigger for these dock windows.
        unsafe {
            touch_user_time(xlib, display, win);
            (xlib.XRaiseWindow)(display, win);
            (xlib.XFlush)(display);
        }
    }

    /// Set `win`'s `_NET_WM_USER_TIME` to now, so Mutter takes the stacking request that follows
    /// on the same connection (see the module docs).
    unsafe fn touch_user_time(xlib: &xlib::Xlib, display: *mut xlib::Display, win: xlib::Window) {
        let Some(time) = server_time(xlib) else {
            return;
        };
        unsafe {
            let user_time = time as std::ffi::c_long;
            (xlib.XChangeProperty)(
                display,
                win,
                atom(xlib, display, b"_NET_WM_USER_TIME\0"),
                xlib::XA_CARDINAL,
                32,
                xlib::PropModeReplace,
                (&user_time as *const std::ffi::c_long).cast(),
                1,
            );
        }
    }

    /// The X server's current time. X only hands out timestamps with events, so this appends
    /// nothing to a property on a window of its own and reads the time off the `PropertyNotify`.
    /// A connection of its own too, so winit's event queue is never touched. One round trip, but
    /// a correction can be dozens of restacks, so within [`CLOCK_REUSE`] of the last one the
    /// elapsed time is added on instead (X timestamps are milliseconds).
    fn server_time(xlib: &xlib::Xlib) -> Option<xlib::Time> {
        const CLOCK_REUSE: std::time::Duration = std::time::Duration::from_millis(50);

        struct Clock {
            display: *mut xlib::Display,
            window: xlib::Window,
            property: xlib::Atom,
            last: Option<(std::time::Instant, xlib::Time)>,
        }
        // Only ever used behind the mutex.
        unsafe impl Send for Clock {}

        static CLOCK: OnceLock<Option<Mutex<Clock>>> = OnceLock::new();
        let clock = CLOCK.get_or_init(|| unsafe {
            let display = (xlib.XOpenDisplay)(std::ptr::null());
            if display.is_null() {
                tracing::warn!("Couldn't open an X connection for timestamps");
                return None;
            }
            let root = (xlib.XDefaultRootWindow)(display);
            let window = (xlib.XCreateSimpleWindow)(display, root, 0, 0, 1, 1, 0, 0, 0);
            (xlib.XSelectInput)(display, window, xlib::PropertyChangeMask);
            let property = atom(xlib, display, b"LEWDWARE_TIMESTAMP\0");
            Some(Mutex::new(Clock {
                display,
                window,
                property,
                last: None,
            }))
        });
        let mut clock = clock.as_ref()?.lock().ok()?;
        if let Some((at, time)) = clock.last {
            let elapsed = at.elapsed();
            if elapsed < CLOCK_REUSE {
                return Some(time + elapsed.as_millis() as xlib::Time);
            }
        }
        let time = unsafe {
            (xlib.XChangeProperty)(
                clock.display,
                clock.window,
                clock.property,
                xlib::XA_STRING,
                8,
                xlib::PropModeAppend,
                std::ptr::null(),
                0,
            );
            let mut event: xlib::XEvent = std::mem::zeroed();
            (xlib.XWindowEvent)(
                clock.display,
                clock.window,
                xlib::PropertyChangeMask,
                &mut event,
            );
            event.property.time
        };
        clock.last = Some((std::time::Instant::now(), time));
        Some(time)
    }

    pub fn lock(_: &Window) {}

    /// Call `on_change` with the window manager's stacking order (EWMH
    /// `_NET_CLIENT_LIST_STACKING`: every managed window, bottom to top, as X window ids) once
    /// at the start and then each time it changes. Changes that arrive together are reported
    /// once, as the latest order.
    ///
    /// Runs on its own thread with its own X connection, so it hears about a change as soon as
    /// the window manager makes it rather than when winit next wakes up. Stops when `on_change`
    /// returns `false`.
    pub fn watch(on_change: impl Fn(Vec<u64>) -> bool + Send + 'static) {
        let spawned = std::thread::Builder::new()
            .name("x11-stacking".into())
            .spawn(move || unsafe { watch_stacking(on_change) });
        if let Err(err) = spawned {
            tracing::warn!("Couldn't start watching the window stacking order: {err}");
        }
    }

    unsafe fn watch_stacking(on_change: impl Fn(Vec<u64>) -> bool) {
        let Some(xlib) = xlib() else {
            return;
        };
        unsafe {
            let display = (xlib.XOpenDisplay)(std::ptr::null());
            if display.is_null() {
                tracing::warn!("Couldn't open an X connection to watch the stacking order");
                return;
            }
            let root = (xlib.XDefaultRootWindow)(display);
            let stacking = atom(xlib, display, b"_NET_CLIENT_LIST_STACKING\0");
            (xlib.XSelectInput)(display, root, xlib::PropertyChangeMask);

            let is_stacking = |event: &xlib::XEvent| {
                event.get_type() == xlib::PropertyNotify && event.property.atom == stacking
            };
            let mut event: xlib::XEvent = std::mem::zeroed();
            // The order as it is now, then each change. Nothing if the window manager doesn't
            // publish one.
            let windows = read_windows(xlib, display, root, stacking);
            if !windows.is_empty() && !on_change(windows) {
                (xlib.XCloseDisplay)(display);
                return;
            }
            loop {
                (xlib.XNextEvent)(display, &mut event);
                let mut changed = is_stacking(&event);
                while (xlib.XPending)(display) > 0 {
                    (xlib.XNextEvent)(display, &mut event);
                    changed |= is_stacking(&event);
                }
                if changed && !on_change(read_windows(xlib, display, root, stacking)) {
                    break;
                }
            }
            (xlib.XCloseDisplay)(display);
        }
    }

    unsafe fn read_windows(
        xlib: &xlib::Xlib,
        display: *mut xlib::Display,
        window: xlib::Window,
        property: xlib::Atom,
    ) -> Vec<u64> {
        unsafe {
            let mut actual_type = 0;
            let mut actual_format = 0;
            let mut count = 0;
            let mut remaining = 0;
            let mut data: *mut u8 = std::ptr::null_mut();
            let status = (xlib.XGetWindowProperty)(
                display,
                window,
                property,
                0,
                i64::from(i32::MAX) as std::ffi::c_long,
                xlib::False,
                xlib::XA_WINDOW,
                &mut actual_type,
                &mut actual_format,
                &mut count,
                &mut remaining,
                &mut data,
            );
            if status != xlib::Success as i32 || data.is_null() {
                return Vec::new();
            }
            // Format-32 properties come back as an array of C longs.
            let windows = if actual_format == 32 {
                std::slice::from_raw_parts(data.cast::<std::ffi::c_ulong>(), count as usize)
                    .iter()
                    // `c_ulong` is only 64 bits on some targets.
                    .map(
                        #[allow(clippy::useless_conversion)]
                        |&window| u64::from(window),
                    )
                    .collect()
            } else {
                Vec::new()
            };
            (xlib.XFree)(data.cast());
            windows
        }
    }

    pub fn place_below(window: &Window, sibling: &Window) {
        place_next_to(window, sibling, xlib::Below);
    }

    /// Put `window` directly above `sibling`. Mutter, which only moves a window that is on the
    /// wrong side of the sibling, needs this to move one up (see `StackOrder::reconcile`).
    pub fn place_above(window: &Window, sibling: &Window) {
        place_next_to(window, sibling, xlib::Above);
    }

    fn place_next_to(window: &Window, sibling: &Window, stack_mode: std::ffi::c_int) {
        let (Some(xlib), Some((display, win)), Some((_, sibling))) =
            (xlib(), handles(window), handles(sibling))
        else {
            return;
        };
        unsafe {
            match method(xlib, display) {
                Method::Ewmh => {
                    let mut event: xlib::XEvent = std::mem::zeroed();
                    let message = &mut event.client_message;
                    message.type_ = xlib::ClientMessage;
                    message.window = win;
                    message.message_type = atom(xlib, display, b"_NET_RESTACK_WINDOW\0");
                    message.format = 32;
                    // Source 2 ("pager"): a WM applies focus-stealing rules to source 1
                    // (applications) and may ignore the request; restacking on the user's
                    // behalf is what source 2 is for.
                    message.data.set_long(0, 2);
                    message.data.set_long(1, sibling as std::ffi::c_long);
                    message.data.set_long(2, stack_mode as std::ffi::c_long);
                    let root = (xlib.XDefaultRootWindow)(display);
                    (xlib.XSendEvent)(
                        display,
                        root,
                        xlib::False,
                        xlib::SubstructureRedirectMask | xlib::SubstructureNotifyMask,
                        &mut event,
                    );
                }
                Method::Configure => {
                    touch_user_time(xlib, display, win);
                    let mut changes: xlib::XWindowChanges = std::mem::zeroed();
                    changes.sibling = sibling;
                    changes.stack_mode = stack_mode;
                    (xlib.XReconfigureWMWindow)(
                        display,
                        win,
                        (xlib.XDefaultScreen)(display),
                        (xlib::CWSibling | xlib::CWStackMode) as u32,
                        &mut changes,
                    );
                }
            }
            (xlib.XFlush)(display);
        }
    }
}

#[cfg(target_os = "windows")]
mod imp {
    //! Popups are `WS_EX_TOPMOST` (winit's `AlwaysOnTop`), so they share the topmost band.
    //! `SetWindowPos` with a sibling as `hWndInsertAfter` puts a window directly below it;
    //! `HWND_TOPMOST` puts it on top of the band.
    //!
    //! [`lock`] subclasses the window and strips the z-order part of every `WM_WINDOWPOSCHANGING`
    //! the engine didn't send itself. Activation (a click, or focus moving when another popup
    //! closes) still happens, so text fields keep working, but the window stays where it was.

    use std::cell::Cell;

    use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
    use windows::Win32::UI::Shell::{DefSubclassProc, SetWindowSubclass};
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_TOPMOST, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER, SWP_NOSIZE, SWP_NOZORDER,
        SetWindowPos, WINDOWPOS, WM_WINDOWPOSCHANGING,
    };
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    thread_local! {
        /// Set while the engine's own `SetWindowPos` runs, so the subclass lets it through.
        /// `WM_WINDOWPOSCHANGING` is sent synchronously on the calling thread, which is the
        /// event loop's: every popup belongs to it.
        static RESTACKING: Cell<bool> = const { Cell::new(false) };
    }

    const SUBCLASS_ID: usize = 0x4c57_5a49; // "LWZI"

    unsafe extern "system" fn keep_z_order(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
        _: usize,
        _: usize,
    ) -> LRESULT {
        if message == WM_WINDOWPOSCHANGING && !RESTACKING.get() && lparam.0 != 0 {
            // SAFETY: for this message, lparam points at the WINDOWPOS being applied.
            let pos = unsafe { &mut *(lparam.0 as *mut WINDOWPOS) };
            pos.flags |= SWP_NOZORDER;
        }
        unsafe { DefSubclassProc(hwnd, message, wparam, lparam) }
    }

    pub fn lock(window: &Window) {
        if let Some(hwnd) = hwnd(window) {
            let installed =
                unsafe { SetWindowSubclass(hwnd, Some(keep_z_order), SUBCLASS_ID, 0) }.as_bool();
            if !installed {
                tracing::debug!("SetWindowSubclass failed; clicks may restack this popup");
            }
        }
    }

    fn hwnd(window: &Window) -> Option<HWND> {
        match window.window_handle().ok()?.as_raw() {
            RawWindowHandle::Win32(handle) => Some(HWND(handle.hwnd.get() as *mut _)),
            _ => None,
        }
    }

    fn insert_after(window: HWND, after: HWND) {
        let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_NOOWNERZORDER;
        RESTACKING.set(true);
        let result = unsafe { SetWindowPos(window, Some(after), 0, 0, 0, 0, flags) };
        RESTACKING.set(false);
        if let Err(err) = result {
            tracing::debug!("SetWindowPos failed: {err}");
        }
    }

    pub fn raise(window: &Window) {
        if let Some(window) = hwnd(window) {
            insert_after(window, HWND_TOPMOST);
        }
    }

    pub fn place_below(window: &Window, sibling: &Window) {
        if let (Some(window), Some(sibling)) = (hwnd(window), hwnd(sibling)) {
            insert_after(window, sibling);
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    //! `-[NSWindow orderWindow:relativeTo:]` orders a window directly above or below another in
    //! the same window level, without making it key.

    use objc2::msg_send;
    use objc2::runtime::AnyObject;
    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
    use winit::window::Window;

    const NS_WINDOW_ABOVE: isize = 1;
    const NS_WINDOW_BELOW: isize = -1;

    fn ns_window(window: &Window) -> Option<&AnyObject> {
        let RawWindowHandle::AppKit(handle) = window.window_handle().ok()?.as_raw() else {
            return None;
        };
        // SAFETY: winit's AppKit handle is a live NSView for as long as `window` is borrowed,
        // and this runs on the main thread, where winit's event loop lives.
        unsafe {
            let view: &AnyObject = handle.ns_view.cast().as_ref();
            let window: *mut AnyObject = msg_send![view, window];
            window.as_ref()
        }
    }

    pub fn lock(_: &Window) {}

    fn order(window: &AnyObject, mode: isize, relative_to: isize) {
        unsafe {
            let _: () = msg_send![window, orderWindow: mode, relativeTo: relative_to];
        }
    }

    pub fn raise(window: &Window) {
        if let Some(window) = ns_window(window) {
            // Relative to 0: in front of every window in its level.
            order(window, NS_WINDOW_ABOVE, 0);
        }
    }

    pub fn place_below(window: &Window, sibling: &Window) {
        if let (Some(window), Some(sibling)) = (ns_window(window), ns_window(sibling)) {
            let number: isize = unsafe { msg_send![sibling, windowNumber] };
            order(window, NS_WINDOW_BELOW, number);
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "windows", target_os = "macos")))]
mod imp {
    use winit::window::Window;

    pub fn raise(_: &Window) {}
    pub fn place_below(_: &Window, _: &Window) {}
    pub fn lock(_: &Window) {}
}
