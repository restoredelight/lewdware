//! The "don't flash" rules for busy feedback (`shared-ui/DESIGN.md`, Feedback conventions): a
//! spinner or progress message appears only once the work has taken [`SHOW_AFTER`], so a fast
//! operation never blinks, and once shown it stays for at least [`MIN_VISIBLE`], so a slow one
//! never strobes. [`Gate`] is the timing as plain data; [`use_busy`] wires it to a gpui window.

use std::time::{Duration, Instant};

use gpui_kit::{App, Context, ElementId, Task, Window};

/// How long work must run before its feedback shows.
pub const SHOW_AFTER: Duration = Duration::from_millis(250);
/// How long feedback stays once it has shown.
pub const MIN_VISIBLE: Duration = Duration::from_millis(300);

/// Turns "is the work in flight" into "is its feedback showing". Pure: the caller supplies the
/// time, and is told when to ask again.
#[derive(Debug, Clone)]
pub struct Gate {
    show_after: Duration,
    min_visible: Duration,
    busy_since: Option<Instant>,
    shown_at: Option<Instant>,
}

impl Default for Gate {
    fn default() -> Self {
        Self::new(SHOW_AFTER, MIN_VISIBLE)
    }
}

impl Gate {
    pub fn new(show_after: Duration, min_visible: Duration) -> Self {
        Self {
            show_after,
            min_visible,
            busy_since: None,
            shown_at: None,
        }
    }

    /// Whether the feedback should be showing at `now`, and, if that is going to change on its
    /// own, how long until it does (so the caller can schedule another look).
    pub fn update(&mut self, busy: bool, now: Instant) -> (bool, Option<Duration>) {
        if busy {
            let since = *self.busy_since.get_or_insert(now);
            if self.shown_at.is_none() {
                let elapsed = now.saturating_duration_since(since);
                if elapsed < self.show_after {
                    return (false, Some(self.show_after - elapsed));
                }
                self.shown_at = Some(since + self.show_after);
            }
            return (true, None);
        }
        self.busy_since = None;
        match self.shown_at {
            None => (false, None),
            Some(shown) => {
                let elapsed = now.saturating_duration_since(shown);
                if elapsed >= self.min_visible {
                    self.shown_at = None;
                    (false, None)
                } else {
                    (true, Some(self.min_visible - elapsed))
                }
            }
        }
    }
}

/// A [`Gate`] kept alive across frames, with the timer that wakes the view when it should look
/// again.
pub struct BusyState {
    gate: Gate,
    wake: Option<Task<()>>,
}

/// Whether feedback for `busy` work should be showing now, keyed by `id` (unique among the
/// elements drawn at the same level). Re-renders the calling view when the answer changes without
/// the work doing so.
pub fn use_busy(id: impl Into<ElementId>, busy: bool, window: &mut Window, cx: &mut App) -> bool {
    let state = window.use_keyed_state(id, cx, |_, _| BusyState {
        gate: Gate::default(),
        wake: None,
    });
    state.update(cx, |state, cx: &mut Context<BusyState>| {
        let (visible, wake) = state.gate.update(busy, Instant::now());
        state.wake = wake.map(|after| {
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(after).await;
                let _ = this.update(cx, |_, cx| cx.notify());
            })
        });
        visible
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    #[test]
    fn fast_work_never_shows() {
        let start = Instant::now();
        let mut gate = Gate::default();
        assert_eq!(gate.update(true, start), (false, Some(ms(250))));
        assert_eq!(gate.update(true, start + ms(100)), (false, Some(ms(150))));
        assert_eq!(gate.update(false, start + ms(200)), (false, None));
    }

    #[test]
    fn shows_after_the_delay() {
        let start = Instant::now();
        let mut gate = Gate::default();
        gate.update(true, start);
        assert_eq!(gate.update(true, start + ms(250)), (true, None));
        assert_eq!(gate.update(true, start + ms(900)), (true, None));
    }

    #[test]
    fn stays_for_the_minimum_once_shown() {
        let start = Instant::now();
        let mut gate = Gate::default();
        gate.update(true, start);
        gate.update(true, start + ms(260));
        // Work ends 20ms after the spinner appeared (at 250ms): it stays until 550ms.
        assert_eq!(gate.update(false, start + ms(270)), (true, Some(ms(280))));
        assert_eq!(gate.update(false, start + ms(549)), (true, Some(ms(1))));
        assert_eq!(gate.update(false, start + ms(550)), (false, None));
    }

    #[test]
    fn long_work_hides_at_once() {
        let start = Instant::now();
        let mut gate = Gate::default();
        gate.update(true, start);
        gate.update(true, start + ms(1000));
        assert_eq!(gate.update(false, start + ms(1001)), (false, None));
    }

    #[test]
    fn restarting_while_shown_keeps_it_shown() {
        let start = Instant::now();
        let mut gate = Gate::default();
        gate.update(true, start);
        gate.update(true, start + ms(300));
        assert!(gate.update(false, start + ms(310)).0);
        assert_eq!(gate.update(true, start + ms(320)), (true, None));
    }

    #[test]
    fn delay_restarts_for_new_work() {
        let start = Instant::now();
        let mut gate = Gate::default();
        gate.update(true, start);
        gate.update(false, start + ms(100));
        assert_eq!(gate.update(true, start + ms(200)), (false, Some(ms(250))));
    }
}
