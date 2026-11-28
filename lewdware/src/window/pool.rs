use std::sync::Arc;

use anyhow::Result;
use winit::dpi::LogicalSize;
#[cfg(target_os = "linux")]
use winit::dpi::PhysicalPosition;
use winit::event_loop::ActiveEventLoop;
use winit::window::{Window, WindowAttributes, WindowLevel};

use crate::window::{RenderTarget, WindowState};

use super::opts::WindowOpts;

// ── Linux implementation ──────────────────────────────────────────────────────

/// On Linux we keep two pools (one per X11 visual depth) of hidden Dock-type windows.
/// Windows are moved offscreen rather than unmapped/destroyed to avoid the KWin strut
/// relayout freeze that Dock-type windows trigger on both XUnmapWindow and XDestroyWindow.
/// Where released windows are parked. Physical, not logical: X11 coordinates are 16-bit, so a
/// logical position this far out wraps around onto the screen once scaled (at 2x, -32000 becomes
/// -64000, which X reads as 1536 -- leaving the closed window visible, frozen on its last frame).
#[cfg(target_os = "linux")]
const PARK_POSITION: PhysicalPosition<i32> = PhysicalPosition::new(-30000, -30000);

#[cfg(target_os = "linux")]
pub struct WindowPool {
    transparent: Vec<Arc<Window>>,
    opaque: Vec<Arc<Window>>,
}

#[cfg(target_os = "linux")]
impl WindowPool {
    pub fn new() -> Self {
        Self {
            transparent: Vec::new(),
            opaque: Vec::new(),
        }
    }

    /// Return a window ready to host new content, either from the pool or freshly created.
    pub fn acquire(
        &mut self,
        opts: &WindowOpts,
        event_loop: &ActiveEventLoop,
    ) -> Result<Arc<Window>> {
        let pool = if opts.popup_opts.transparent {
            &mut self.transparent
        } else {
            &mut self.opaque
        };
        if let Some(window) = pool.pop() {
            let _ = window.request_inner_size(LogicalSize::new(
                opts.popup_opts.outer_width,
                opts.popup_opts.outer_height,
            ));

            window.set_cursor_hittest(!opts.popup_opts.click_through)?;

            Ok(window)
        } else {
            new_window(opts, event_loop)
        }
    }

    /// Park the window offscreen and return it to the pool for later reuse.
    pub fn release(&mut self, state: WindowState, target: RenderTarget) {
        let transparent = state.transparent();

        // Dropping the window texture before moving the window can
        // cause the window to flash black before dissappearing
        state.window().set_outer_position(PARK_POSITION);
        drop(target);

        let window = state.into_window();

        if transparent {
            self.transparent.push(window);
        } else {
            self.opaque.push(window);
        }
    }
}

// ── Non-Linux dummy ───────────────────────────────────────────────────────────

/// On non-Linux platforms there is no compositor freeze issue, so this is a simple
/// pass-through: every acquire creates a fresh window, every release drops it.
#[cfg(not(target_os = "linux"))]
pub struct WindowPool;

#[cfg(not(target_os = "linux"))]
impl WindowPool {
    pub fn new() -> Self {
        Self
    }

    pub fn acquire(
        &mut self,
        opts: &WindowOpts,
        event_loop: &ActiveEventLoop,
    ) -> Result<Arc<Window>> {
        new_window(opts, event_loop)
    }

    pub fn release(&mut self, _state: WindowState, _target: RenderTarget) {}
}

// ── Shared window creation ────────────────────────────────────────────────────

fn new_window(opts: &WindowOpts, event_loop: &ActiveEventLoop) -> Result<Arc<Window>> {
    #[allow(unused_mut)]
    let mut attrs = WindowAttributes::default()
        .with_position(opts.position)
        .with_inner_size(LogicalSize::new(
            opts.popup_opts.outer_width,
            opts.popup_opts.outer_height,
        ))
        .with_decorations(false)
        .with_window_level(WindowLevel::AlwaysOnTop)
        .with_resizable(false)
        .with_visible(false)
        .with_transparent(opts.popup_opts.transparent);

    #[cfg(target_os = "linux")]
    {
        use winit::platform::x11::{WindowAttributesExtX11, WindowType};
        attrs = attrs.with_x11_window_type(vec![WindowType::Dock]);
    }

    #[cfg(target_os = "windows")]
    {
        use winit::platform::windows::WindowAttributesExtWindows;
        attrs = attrs.with_skip_taskbar(true);
    }

    let window = event_loop.create_window(attrs)?;
    super::stacking::lock(&window);
    // Map it straight away, parked like a pooled window, so every popup is mapped long before it
    // is shown. A window the window manager hasn't taken on yet can't be placed: Mutter and
    // xfwm4 stack it by their own rules once they do, whatever was asked before (see
    // `app/stacking.rs`).
    #[cfg(target_os = "linux")]
    {
        window.set_outer_position(PARK_POSITION);
        window.set_visible(true);
    }
    Ok(Arc::new(window))
}
