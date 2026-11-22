//! Auto-repeat that follows the key rather than the event queue (ported from the Tauri editor's
//! `keyRepeat.ts`).
//!
//! A held arrow key arrives as a stream of key-downs at the desktop's own repeat rate, around
//! thirty a second. Stepping once per event is wrong where a step is dear: the viewer loads a
//! full-size image or video, the grid scrolls onto rows of thumbnails that have to be decoded. The
//! repeats queue up behind that work, and the queue is still draining when the key comes up, so
//! the selection carries on moving after you let go. Rate-limiting the handler thins that out
//! without ending it, since a limiter can't tell a backlogged repeat from a live one.
//!
//! So the repeats don't drive the stepping. The first press steps, the first repeat steps and
//! starts a clock, and from then on the clock steps at a pace the surface can keep up with. Every
//! repeat behind it is a no-op, however deep the backlog. A key-up stops the clock, and arrives
//! after the queued repeats, so the last step is the one the clock had reached.
//!
//! This is the state machine; the view owns the timer (see [`KeyRepeater::interval`]) and calls
//! [`KeyRepeater::tick`] from it.

use std::time::{Duration, Instant};

/// How long the clock keeps stepping with no word that the key is still down. The repeats don't
/// pace the stepping, but their arrival is the proof of the hold, and the only proof left when a
/// key-up never comes (another window taking focus mid-hold). Well clear of the slowest repeat
/// rate a desktop offers (2 a second).
pub const HELD_TIMEOUT: Duration = Duration::from_millis(1000);

/// What a key-down asks of the view.
#[derive(Debug, PartialEq, Eq)]
pub enum Press {
    /// Step now.
    Step,
    /// Step now, and start the clock (the view runs a timer calling [`KeyRepeater::tick`]).
    StepAndStart,
    /// The clock has it.
    Ignore,
}

pub struct KeyRepeater {
    interval: Duration,
    /// The key being repeated.
    key: Option<String>,
    running: bool,
    /// When the desktop last said the key was down.
    seen: Instant,
}

impl KeyRepeater {
    pub fn new(interval: Duration) -> Self {
        Self {
            interval,
            key: None,
            running: false,
            seen: Instant::now(),
        }
    }

    /// The gap between steps taken while the key is held.
    pub fn interval(&self) -> Duration {
        self.interval
    }

    /// Offers a key-down. `held` is the event's repeat flag.
    pub fn press(&mut self, key: &str, held: bool, now: Instant) -> Press {
        if self.key.as_deref() != Some(key) {
            self.stop();
        }
        self.key = Some(key.to_string());
        self.seen = now;
        if !held {
            // A press of your own always steps, at once: only repeats are paced.
            return Press::Step;
        }
        // The first repeat is a step too: the desktop's repeat delay has passed, and that delay
        // is the user's setting for when a hold starts moving.
        if self.running {
            Press::Ignore
        } else {
            self.running = true;
            Press::StepAndStart
        }
    }

    /// Offers a key-up. True when it ended the hold.
    pub fn release(&mut self, key: &str) -> bool {
        if self.key.as_deref() == Some(key) {
            self.stop();
            true
        } else {
            false
        }
    }

    /// Ends any hold: losing focus, closing the surface.
    pub fn stop(&mut self) {
        self.key = None;
        self.running = false;
    }

    /// The clock's beat: true to step, false once the hold is over (and the timer should end).
    pub fn tick(&mut self, now: Instant) -> bool {
        if !self.running {
            return false;
        }
        if now.saturating_duration_since(self.seen) > HELD_TIMEOUT {
            self.stop();
            return false;
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repeater() -> (KeyRepeater, Instant) {
        (KeyRepeater::new(Duration::from_millis(60)), Instant::now())
    }

    #[test]
    fn a_fresh_press_steps_and_a_repeat_starts_the_clock() {
        let (mut r, t) = repeater();
        assert_eq!(r.press("right", false, t), Press::Step);
        assert!(!r.tick(t), "no clock before a repeat");
        assert_eq!(r.press("right", true, t), Press::StepAndStart);
        assert!(r.tick(t));
    }

    #[test]
    fn repeats_behind_the_clock_do_nothing() {
        let (mut r, t) = repeater();
        r.press("right", true, t);
        for _ in 0..50 {
            assert_eq!(r.press("right", true, t), Press::Ignore);
        }
    }

    #[test]
    fn release_stops_the_clock_only_for_the_held_key() {
        let (mut r, t) = repeater();
        r.press("right", true, t);
        assert!(!r.release("left"));
        assert!(r.tick(t));
        assert!(r.release("right"));
        assert!(!r.tick(t));
    }

    #[test]
    fn another_key_restarts_the_hold() {
        let (mut r, t) = repeater();
        r.press("right", true, t);
        assert_eq!(r.press("left", false, t), Press::Step);
        assert!(!r.tick(t));
        assert_eq!(r.press("left", true, t), Press::StepAndStart);
    }

    #[test]
    fn the_clock_gives_up_when_no_repeat_vouches_for_the_hold() {
        let (mut r, t) = repeater();
        r.press("right", true, t);
        assert!(r.tick(t + HELD_TIMEOUT));
        assert!(!r.tick(t + HELD_TIMEOUT + Duration::from_millis(1)));
        // And a later repeat starts it again.
        assert_eq!(
            r.press("right", true, t + HELD_TIMEOUT * 2),
            Press::StepAndStart
        );
    }

    #[test]
    fn repeats_keep_the_clock_alive() {
        let (mut r, t) = repeater();
        r.press("right", true, t);
        r.press("right", true, t + HELD_TIMEOUT);
        assert!(r.tick(t + HELD_TIMEOUT * 2));
    }
}
