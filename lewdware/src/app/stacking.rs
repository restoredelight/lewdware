//! Keeping popups in `z_index` order.
//!
//! [`StackOrder`](crate::window::stack_order::StackOrder) is the model and `window::stacking` the
//! platform calls. Every shown window goes into the model and is placed relative to its
//! neighbour; a `set_z_index` moves it. What the window system does by itself on a click is the
//! hard part, and it differs per platform (all measured on the VMs, 2026-11-22 and 2026-11-27):
//!
//! - Windows: `stacking::lock` vetoes the system's restack, so a click restacks nothing until
//!   the engine says so.
//! - macOS: a click (and a newly shown window becoming key) orders the window to the front of
//!   its level. The `Focused` event follows straight away, and putting it back then is enough.
//! - X11: the window manager raises on a click, and the engine can neither stop it nor know when
//!   it will: Mutter raises before the press reaches us (and again a few tens of milliseconds
//!   later), KWin after focus has moved (50-250 ms later), xfwm4 on the press. Mutter also drops
//!   a popup it raised earlier to the very bottom when another is clicked or raised. So the
//!   engine watches the window manager's stacking list ([`Screen::watch`]) and puts the model's
//!   order back the moment it changes ([`LewdwareApp::screen_restacked`]), keeping only a raise
//!   among equals.
//!
//!   Every restack the engine sends is noted down as the orders the window manager should pass
//!   through (`Expected`), so its own progress is waited for and anything else is corrected at
//!   once, in the fewest moves that mean the same to every window manager (`plan_moves`). A popup
//!   is only placed and shown once the window manager lists it (`Screen::unlisted`).
//!
//!   The wrong order is then on screen for one turn of the window manager per change it makes
//!   (measured in the VMs, 2026-11-28, 40 and 200 popups): a few milliseconds on KWin, xfwm4 and
//!   Muffin, 10-15 ms on Mutter with 40 popups and about 45 ms with 200, where Mutter takes that
//!   long over any restack. Re-applying the whole order on timers instead showed it for 60-80 ms
//!   per click on KWin. Making the window manager keep the order itself, with transient links,
//!   doesn't hold: KWin cuts transient chains at 20 windows, and Mutter only honours group
//!   transients for dialog-type windows, which popups aren't.

#[cfg(target_os = "linux")]
use std::collections::HashMap;
#[cfg(target_os = "linux")]
use std::sync::{Arc, Mutex};
#[cfg(target_os = "linux")]
use std::time::{Duration, Instant};

use crate::lua::ItemId;
use crate::window::stack_order::Restack;
#[cfg(target_os = "linux")]
use crate::window::stack_order::Seen;
use crate::window::{Popup, stacking};

#[cfg(target_os = "linux")]
use super::UserEvent;
use super::{ItemSlot, LewdwareApp};

/// How many corrections of the window manager's order are made in a second; any more wait. A
/// window manager that insists on its own order would otherwise be fought forever, a restack each
/// way per frame. A correction that has to wait is put off, not dropped: nothing may change on
/// screen after it to bring another chance.
#[cfg(target_os = "linux")]
const MAX_CORRECTIONS_PER_SECOND: usize = 30;

/// How long the window manager may stay partway through the engine's restacks before the order
/// it shows is corrected anyway. A request it ignored would otherwise be waited on forever. If it
/// has shown nothing new at all since, it isn't acting on requests right now (Muffin falls
/// seconds behind with a couple of hundred windows), and sending the same ones again would only
/// add to its backlog: the engine waits for the next order it shows instead.
#[cfg(target_os = "linux")]
const STUCK: Duration = Duration::from_millis(100);

/// How long a new popup waits for the window manager to list it before it is shown anyway (see
/// `Screen::unlisted`). The list may never have it: not every window manager publishes one.
#[cfg(target_os = "linux")]
const WAIT_FOR_LISTING: Duration = Duration::from_millis(250);

/// X11: what the engine knows of the window manager's order and what it has asked of it.
#[cfg(target_os = "linux")]
#[derive(Default)]
pub(super) struct Screen {
    /// The window manager's latest stacking order: every managed window, bottom to top.
    observed: Vec<u64>,
    /// The orders it should show while it carries out the engine's restacks (see `Expected`).
    expected: crate::window::stack_order::Expected<u64>,
    /// When it should have got through `expected`, or been seen getting further.
    deadline: Option<Instant>,
    /// Whether it has shown an order since the engine last asked it for something.
    heard_since_asked: bool,
    /// When the engine corrected it, over the last second, for the rate limit.
    corrections: Vec<Instant>,
    /// A correction is due but waits for the rate limit.
    correction_due: bool,
    /// Popups that are ready to show but too new for the window manager to have listed, and
    /// until when to wait for it. A window it hasn't taken on can't be placed: xfwm4 and Mutter
    /// stack it by their own rules once they do, whatever was asked before. So the popup stays
    /// parked until it is listed, a frame or two, and is then placed and shown.
    unlisted: Vec<(ItemId, Instant)>,
    /// The watcher's latest order, not yet taken by the event loop.
    latest: Arc<Mutex<Option<Observed>>>,
}

/// X11: the window manager's stacking order (X window ids, bottom to top) and when it was read.
#[cfg(target_os = "linux")]
type Observed = (Vec<u64>, Instant);

#[cfg(target_os = "linux")]
impl Screen {
    /// Start watching the window manager's stacking order, waking the event loop when it
    /// changes. Changes that come in while the event loop is busy (creating windows, say)
    /// replace each other: only the latest order is worth acting on.
    pub(super) fn watch(proxy: winit::event_loop::EventLoopProxy<UserEvent>) -> Self {
        let screen = Self::default();
        let latest = screen.latest.clone();
        stacking::watch(move |windows| {
            let Ok(mut slot) = latest.lock() else {
                return false;
            };
            let waiting = slot.replace((windows, Instant::now())).is_some();
            drop(slot);
            waiting || proxy.send_event(UserEvent::Stacking).is_ok()
        });
        screen
    }
}

impl LewdwareApp {
    /// Show a finished popup and put it in its place among the others.
    ///
    /// On X11 the window is placed first: it is already mapped (parked offscreen, see `pool.rs`),
    /// so it then appears in its place rather than on top for a moment. Elsewhere it is shown
    /// first: restacking a hidden window on macOS orders it in, and showing it then brings it to
    /// the front.
    pub(super) fn show_popup(&mut self, id: ItemId, popup: Popup) {
        #[cfg(not(target_os = "linux"))]
        popup.state.show();
        let z_index = popup.state.z_index();
        #[cfg(target_os = "linux")]
        let window = u64::from(popup.state.window().id());
        self.items.insert(id, ItemSlot::Window(popup));
        let restack = self.stack.insert(id, z_index);
        #[cfg(target_os = "linux")]
        if !self.screen.observed.is_empty() && !self.screen.observed.contains(&window) {
            // Too new for the window manager to have taken it on (see `Screen::unlisted`).
            self.screen
                .unlisted
                .push((id, Instant::now() + WAIT_FOR_LISTING));
            return;
        }
        self.restack(id, restack);
        #[cfg(target_os = "linux")]
        self.show_placed(id);
    }

    /// X11: show a popup that has been put in its place, parked until now.
    #[cfg(target_os = "linux")]
    fn show_placed(&self, id: ItemId) {
        if let Some(ItemSlot::Window(popup)) = self.items.get(&id) {
            popup.state.show();
        }
    }

    /// X11: place and show the popups waiting for the window manager to list them that it now
    /// has, or that have waited long enough.
    #[cfg(target_os = "linux")]
    fn show_listed(&mut self, now: Instant) {
        if self.screen.unlisted.is_empty() {
            return;
        }
        let observed: std::collections::HashSet<u64> =
            self.screen.observed.iter().copied().collect();
        let (ready, waiting): (Vec<_>, Vec<_>) = std::mem::take(&mut self.screen.unlisted)
            .into_iter()
            .partition(|&(id, until)| {
                now >= until
                    || self
                        .popup_window(id)
                        .is_some_and(|window| observed.contains(&u64::from(window.id())))
            });
        self.screen.unlisted = waiting;
        for (id, _) in ready {
            self.restack(id, Restack::Nothing);
            self.show_placed(id);
        }
    }

    /// `Window:set_z_index()` on a shown window. `false` if it isn't shown.
    pub(super) fn set_shown_z_index(&mut self, id: ItemId, z_index: i32) -> bool {
        match self.stack.set_z_index(id, z_index) {
            Some(restack) => {
                self.restack(id, restack);
                true
            }
            None => false,
        }
    }

    /// The user pressed a mouse button on a popup, or it gained focus. Either way it now belongs
    /// on top of its equals, and on X11 the window manager may be about to raise it further (or
    /// already has).
    pub(super) fn popup_raised_by_system(&mut self, id: ItemId) {
        let restack = self.stack.raised_by_system(id);
        self.restack(id, restack);
    }

    /// `popup`, now out of `items`, is closing.
    pub(super) fn popup_closed(&mut self, id: ItemId, popup: &Popup) {
        self.stack.remove(id);
        #[cfg(target_os = "linux")]
        self.screen.unlisted.retain(|&(waiting, _)| waiting != id);
        #[cfg(target_os = "linux")]
        self.screen
            .expected
            .forget(u64::from(popup.state.window().id()));
        #[cfg(not(target_os = "linux"))]
        let _ = popup;
    }

    /// Move `id` to where the model, just changed, now has it. `restack` is the model's own idea
    /// of that move, right where "below" means directly below. On X11 it is worked out again
    /// from where the window manager will have the window, and the order it should then show is
    /// noted down (see [`Screen`]).
    fn restack(&mut self, id: ItemId, restack: Restack<ItemId>) {
        #[cfg(target_os = "linux")]
        {
            let _ = restack;
            if self
                .screen
                .unlisted
                .iter()
                .any(|&(waiting, _)| waiting == id)
            {
                // Placed once it is listed.
                return;
            }
            let positions = self.screen_positions();
            let place = |id: ItemId| {
                self.popup_window(id)
                    .and_then(|window| positions.get(&u64::from(window.id())))
            };
            let restacks = self
                .stack
                .placement(id, |a, b| place(a).zip(place(b)).map(|(a, b)| a > b));
            if restacks.is_empty() {
                return;
            }
            if self.screen.expected.is_empty() {
                // Where everything is now, so an order from before the request lands isn't
                // taken for the window manager's doing.
                let mut before: Vec<(usize, u64)> = self
                    .stack
                    .keys()
                    .filter_map(|id| self.popup_window(id))
                    .map(|window| u64::from(window.id()))
                    .filter_map(|window| positions.get(&window).map(|&at| (at, window)))
                    .collect();
                before.sort_unstable();
                self.screen
                    .expected
                    .push(before.into_iter().map(|(_, window)| window).collect());
            }
            let after = self.model_on_screen();
            self.screen.expected.push(after);
            self.screen.heard_since_asked = false;
            self.screen
                .deadline
                .get_or_insert_with(|| Instant::now() + STUCK);
            for restack in restacks {
                self.apply_restack(id, restack);
            }
        }
        #[cfg(not(target_os = "linux"))]
        self.apply_restack(id, restack);
    }

    /// X11: where each window will be in the window manager's order (bottom to top) once the
    /// restacks on the way land: the order last seen, with the model's windows rearranged among
    /// the places they have in it as the last order expected says.
    #[cfg(target_os = "linux")]
    fn screen_positions(&self) -> HashMap<u64, usize> {
        let mut positions: HashMap<u64, usize> = self
            .screen
            .observed
            .iter()
            .enumerate()
            .map(|(at, &window)| (window, at))
            .collect();
        if let Some(last) = self.screen.expected.last() {
            let mut places: Vec<usize> = last
                .iter()
                .filter_map(|window| positions.get(window).copied())
                .collect();
            if places.len() == last.len() {
                places.sort_unstable();
                for (&window, place) in last.iter().zip(places) {
                    positions.insert(window, place);
                }
            }
        }
        positions
    }

    /// X11: the model's order, as X window ids.
    #[cfg(target_os = "linux")]
    fn model_on_screen(&self) -> Vec<u64> {
        self.stack
            .keys()
            .filter_map(|id| self.popup_window(id))
            .map(|window| u64::from(window.id()))
            .collect()
    }

    /// X11: the window manager's stacking order changed (see [`Screen::watch`]).
    #[cfg(target_os = "linux")]
    pub(super) fn screen_restacked(&mut self) {
        let latest = self
            .screen
            .latest
            .lock()
            .ok()
            .and_then(|mut slot| slot.take());
        if let Some((windows, read_at)) = latest {
            self.screen_shows(windows, read_at);
        }
    }

    /// X11: the window manager's stacking order is now `windows` (X window ids, bottom to top).
    /// If it is on the way to what the engine asked for, wait for the rest. Otherwise the window
    /// manager did it: keep a raise among equals, and put everything else back.
    #[cfg(target_os = "linux")]
    fn screen_shows(&mut self, windows: Vec<u64>, read_at: Instant) {
        let seen = self.screen.expected.seen(&windows);
        self.screen.observed = windows;
        self.screen.heard_since_asked = true;
        tracing::trace!(
            "stacking: {seen:?}, {} µs after it was read",
            read_at.elapsed().as_micros()
        );
        match seen {
            Seen::Arrived => {
                self.screen.deadline = None;
                self.screen.correction_due = false;
            }
            // Only progress buys more time: an order from before the engine's restacks may
            // also be the window manager's own doing, shown for as long as a burst of them lasts.
            Seen::Partway(true) => self.screen.deadline = Some(Instant::now() + STUCK),
            Seen::Partway(false) => {}
            Seen::Unexpected => self.correct_screen(Instant::now()),
        }
        self.show_listed(Instant::now());
    }

    /// X11: put the window manager's last order back to the model's, if the rate limit allows.
    #[cfg(target_os = "linux")]
    fn correct_screen(&mut self, now: Instant) {
        self.screen
            .corrections
            .retain(|&at| now.duration_since(at) < Duration::from_secs(1));
        if self.screen.corrections.len() >= MAX_CORRECTIONS_PER_SECOND {
            // `run_pending_correction` comes back to it.
            self.screen.correction_due = true;
            return;
        }
        self.screen.correction_due = false;

        let observed: Vec<ItemId> = self
            .screen
            .observed
            .iter()
            .filter_map(|&window| {
                self.window_ids
                    .get(&winit::window::WindowId::from(window))
                    .copied()
            })
            .collect();
        let moves = self.stack.reconcile(&observed);
        self.screen.expected.clear();
        self.screen.deadline = None;
        if moves.is_empty() {
            return;
        }
        tracing::trace!(
            "stacking: correcting {} of {}",
            moves.len(),
            self.stack.keys().len()
        );
        self.screen.corrections.push(now);
        // Every order the window manager passes through on the way.
        let mut order = self.stack.ours(&observed);
        let window = |id: ItemId| self.popup_window(id).map(|w| u64::from(w.id()));
        let to_screen = |order: &[ItemId]| order.iter().filter_map(|&id| window(id)).collect();
        let mut states: Vec<Vec<u64>> = vec![to_screen(&order)];
        for &(id, restack) in &moves {
            crate::window::stack_order::apply_restack(&mut order, id, restack);
            states.push(to_screen(&order));
        }
        for state in states {
            self.screen.expected.push(state);
        }
        self.screen.deadline = Some(now + STUCK);
        self.screen.heard_since_asked = false;
        for (id, restack) in moves {
            self.apply_restack(id, restack);
        }
    }

    /// X11: a correction that had to wait for the rate limit, or restacks the window manager
    /// seems to have ignored, once it is time. Returns when to check again, for the event loop
    /// to wake up for it.
    #[cfg(target_os = "linux")]
    pub(super) fn run_pending_correction(&mut self, now: Instant) -> Option<Instant> {
        let stuck = self.screen.deadline.is_some_and(|deadline| now >= deadline);
        if stuck && !self.screen.heard_since_asked {
            tracing::debug!("stacking: the window manager isn't answering; waiting for it");
            self.screen.expected.clear();
            self.screen.deadline = None;
        } else if self.screen.correction_due || stuck {
            self.correct_screen(now);
        }
        self.show_listed(now);
        let retry = self.screen.correction_due.then(|| {
            let oldest = self.screen.corrections.iter().min().copied().unwrap_or(now);
            oldest + Duration::from_secs(1)
        });
        let unlisted = self.screen.unlisted.iter().map(|&(_, until)| until).min();
        [retry, self.screen.deadline, unlisted]
            .into_iter()
            .flatten()
            .min()
    }

    #[cfg(not(target_os = "linux"))]
    pub(super) fn run_pending_correction(
        &mut self,
        _now: std::time::Instant,
    ) -> Option<std::time::Instant> {
        None
    }

    fn popup_window(&self, id: ItemId) -> Option<&winit::window::Window> {
        match self.items.get(&id) {
            Some(ItemSlot::Window(popup)) => Some(popup.state.window()),
            _ => None,
        }
    }

    fn apply_restack(&self, id: ItemId, restack: Restack<ItemId>) {
        let Some(window) = self.popup_window(id) else {
            return;
        };
        match restack {
            Restack::Raise => stacking::raise(window),
            Restack::Below(above) => {
                if let Some(above) = self.popup_window(above) {
                    stacking::place_below(window, above);
                }
            }
            #[cfg(target_os = "linux")]
            Restack::Above(below) => {
                if let Some(below) = self.popup_window(below) {
                    stacking::place_above(window, below);
                }
            }
            // Only X11 corrections ask for it.
            #[cfg(not(target_os = "linux"))]
            Restack::Above(_) => {}
            Restack::Nothing => {}
        }
    }
}
