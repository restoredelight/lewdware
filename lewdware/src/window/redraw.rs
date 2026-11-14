use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use winit::event_loop::EventLoopProxy;

use crate::app::UserEvent;

/// A cloneable per-window dirty flag.
///
/// Windows are not drawn when they ask to be: `LewdwareApp::about_to_wait` draws every window
/// whose flag is set, together, into one GPU submission (see `FrameBatch`). Asking therefore only
/// sets the flag, and makes sure the event loop wakes up to see it: the first request since the
/// loop last woke posts one `UserEvent::RedrawRequested`, and the rest ride on that same event.
///
/// This deliberately does not go through winit's `Window::request_redraw`. That delivers a
/// `RedrawRequested` per window on a later pass of the loop, and a window drawn in
/// `about_to_wait` would then be drawn a second time when it arrived.
#[derive(Clone)]
pub struct RedrawRequester {
    redraw: Arc<AtomicBool>,
    /// `None` only in tests, which have no event loop to wake.
    wake: Option<Wake>,
}

#[derive(Clone)]
struct Wake {
    event_loop_proxy: EventLoopProxy<UserEvent>,
    /// Shared by every window: set while one wake-up event is already queued.
    pending: Arc<AtomicBool>,
}

impl RedrawRequester {
    pub fn new(
        event_loop_proxy: EventLoopProxy<UserEvent>,
        wakeup_pending: Arc<AtomicBool>,
    ) -> Self {
        Self {
            redraw: Arc::new(AtomicBool::new(false)),
            wake: Some(Wake {
                event_loop_proxy,
                pending: wakeup_pending,
            }),
        }
    }

    /// Ask for the window to be drawn. Safe from any thread (egui's repaint callback is one
    /// caller that need not be on the main thread).
    pub fn request_redraw(&self) {
        self.redraw.store(true, Ordering::Release);

        if let Some(wake) = &self.wake
            && !wake.pending.swap(true, Ordering::AcqRel)
            && wake
                .event_loop_proxy
                .send_event(UserEvent::RedrawRequested)
                .is_err()
        {
            // Permit a retry if the event loop is temporarily unavailable. Once it has closed,
            // this value no longer matters.
            wake.pending.store(false, Ordering::Release);
        }
    }

    /// Set the flag without waking the loop, for a redraw winit itself reported (an expose):
    /// that arrives inside the loop, which reaches `about_to_wait` before it next sleeps.
    pub fn mark(&self) {
        self.redraw.store(true, Ordering::Release);
    }

    /// A requester with nothing to notify, for tests that build window pieces headlessly.
    #[cfg(test)]
    pub fn detached() -> Self {
        Self {
            redraw: Arc::new(AtomicBool::new(false)),
            wake: None,
        }
    }

    pub fn take_requested(&self) -> bool {
        self.redraw.swap(false, Ordering::AcqRel)
    }
}
