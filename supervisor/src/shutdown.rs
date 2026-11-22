//! Noticing that we are being stopped, and telling the schedule engine who stopped us.
//!
//! The engine learns the user's week from the gaps it cannot see through (`state.rs`), so "the
//! supervisor was not running" has to come with a reason attached. Two of them are ours to know
//! for certain -- the idle self-terminate and scheduling being switched off both go through
//! `Control` -- and this module covers the third: the session or the machine going away under us.
//!
//! | | signal | recorded as |
//! |---|---|---|
//! | logout, shutdown, reboot | `SIGTERM`, `SIGHUP` / `CTRL_LOGOFF`, `CTRL_SHUTDOWN` | [`LastStop::System`] |
//! | somebody stopping the supervisor by hand | `SIGINT` / `CTRL_C`, `CTRL_BREAK`, `CTRL_CLOSE` | [`LastStop::Supervisor`] |
//!
//! Missing the signal is survivable rather than wrong: an unrecorded stop reads as absence, which
//! is the right answer for the causes that leave no chance to record anything (a power cut, a
//! `SIGKILL`) and for a logout we failed to hook. The Windows handlers in particular only fire
//! for a process with a console, and the supervisor is normally spawned without one -- so there
//! the machine-going-away case usually lands on that fallback, arriving at the same reading by a
//! duller route.

use std::time::Duration;

use async_channel::Sender;

use crate::control::ControlMessage;
use crate::state::LastStop;

/// How long `Control` gets to write the record before the process leaves without it.
const GRACE: Duration = Duration::from_secs(5);

pub fn spawn(control_tx: Sender<ControlMessage>) {
    platform::spawn(control_tx);
}

/// Hands the stop to `Control`, which records it and exits the process itself.
async fn report(control_tx: Sender<ControlMessage>, stop: LastStop) {
    tracing::info!("stopping: {stop:?}");
    let _ = control_tx.send(ControlMessage::Stopping { stop }).await;

    // The backstop for a control loop too busy to get there. The OS is already counting down to a
    // hard kill, and leaving a second late without the record helps nobody.
    smol::Timer::after(GRACE).await;
    tracing::warn!("the control loop did not act on the stop; exiting anyway");
    std::process::exit(0);
}

#[cfg(unix)]
mod platform {
    use async_channel::Sender;
    use async_signal::{Signal, Signals};
    use futures_lite::StreamExt;

    use crate::control::ControlMessage;
    use crate::state::LastStop;

    pub fn spawn(control_tx: Sender<ControlMessage>) {
        // `SIGTERM` is what a logout, a shutdown and a `systemctl stop` all arrive as, and
        // `SIGHUP` is the session's own end. `SIGINT` is a person at a terminal, which is a very
        // different thing: the machine is still there, and so, presumably, is its user.
        let mut signals = match Signals::new([Signal::Term, Signal::Hup, Signal::Int]) {
            Ok(signals) => signals,
            Err(err) => {
                // Not fatal: without the handler the stop is simply unrecorded, which is a
                // reading, just a blunter one.
                tracing::warn!("could not listen for stop signals: {err}");
                return;
            }
        };
        smol::spawn(async move {
            // `report` never returns (it ends in `process::exit`), so each signal is handled in a
            // task of its own, once.
            let mut seen = Vec::new();
            while let Some(Ok(signal)) = signals.next().await {
                if seen.contains(&signal) {
                    continue;
                }
                seen.push(signal);
                let stop = match signal {
                    Signal::Term | Signal::Hup => LastStop::System,
                    _ => LastStop::Supervisor,
                };
                smol::spawn(super::report(control_tx.clone(), stop)).detach();
            }
        })
        .detach();
    }
}

#[cfg(windows)]
mod platform {
    use std::sync::OnceLock;
    use std::time::Duration;

    use async_channel::Sender;
    use windows::Win32::System::Console::{
        CTRL_BREAK_EVENT, CTRL_C_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
        SetConsoleCtrlHandler,
    };
    use windows::core::BOOL;

    use crate::control::ControlMessage;
    use crate::state::LastStop;

    /// Console events, from the handler thread Windows runs [`handler`] on to the async side.
    static EVENTS: OnceLock<Sender<u32>> = OnceLock::new();

    /// For CLOSE, LOGOFF and SHUTDOWN, Windows ends the process as soon as the handler returns,
    /// and gives it about five seconds at most before doing so anyway. The handler therefore
    /// holds the process up while `Control` records the stop: `Control` exits the process itself
    /// as soon as it has (and `super::report` is the backstop), so this wait normally never runs
    /// out; the cap is just under Windows' own limit.
    const HOLD: Duration = Duration::from_millis(4500);

    unsafe extern "system" fn handler(event: u32) -> BOOL {
        let holds = match event {
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT => true,
            CTRL_C_EVENT | CTRL_BREAK_EVENT => false,
            _ => return BOOL(0),
        };
        if let Some(events) = EVENTS.get() {
            let _ = events.try_send(event);
        }
        if holds {
            std::thread::sleep(HOLD);
        }
        BOOL(1)
    }

    pub fn spawn(control_tx: Sender<ControlMessage>) {
        let (tx, rx) = async_channel::unbounded();
        if EVENTS.set(tx).is_err() {
            return;
        }
        // See the module docs: a console-less supervisor never receives these, and falls back
        // to an unrecorded stop.
        if let Err(err) = unsafe { SetConsoleCtrlHandler(Some(handler), true) } {
            tracing::warn!("could not listen for console events: {err}");
            return;
        }
        smol::spawn(async move {
            while let Ok(event) = rx.recv().await {
                let stop = match event {
                    CTRL_SHUTDOWN_EVENT | CTRL_LOGOFF_EVENT => LastStop::System,
                    _ => LastStop::Supervisor,
                };
                // `report` never returns, so each event gets a task of its own.
                smol::spawn(super::report(control_tx.clone(), stop)).detach();
            }
        })
        .detach();
    }
}

#[cfg(not(any(unix, windows)))]
mod platform {
    use async_channel::Sender;

    use crate::control::ControlMessage;

    pub fn spawn(_control_tx: Sender<ControlMessage>) {}
}
