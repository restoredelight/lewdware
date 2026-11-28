use std::{cell::Cell, rc::Rc, time::Duration};

use futures_util::future::{AbortHandle, abortable};
use mlua::{ExternalError, UserData, UserDataFields, UserDataMethods};

use crate::exec;
use crate::lua::dev_log::log_noop;

/// A tick this much later than its deadline counts as missed, and the schedule restarts from it
/// rather than firing a burst to catch up.
const MISSED_TICK_TOLERANCE: Duration = Duration::from_millis(5);

/// Spawns `future` detached -- a timer keeps running after Lua drops its handle -- and returns
/// the handle that `stop()` cancels it with.
fn spawn_abortable(future: impl Future<Output = ()> + 'static) -> AbortHandle {
    let (future, handle) = abortable(future);
    exec::spawn_local(async move {
        let _ = future.await;
    })
    .detach();
    handle
}

pub struct Timer {
    task: AbortHandle,
    duration: Duration,
    // Shared with the spawned task, which also flips this on a natural firing -- `stopped` means
    // "guaranteed never to run (again)", not just "stop() was called" (see the doc comment on
    // `stop()`).
    stopped: Rc<Cell<bool>>,
    dev_mode: bool,
}

impl Timer {
    pub fn new(duration: Duration, function: mlua::Function, dev_mode: bool) -> Self {
        let stopped = Rc::new(Cell::new(false));

        let task = spawn_abortable({
            let stopped = stopped.clone();
            async move {
                exec::sleep(duration).await;

                stopped.set(true);
                if let Err(err) = function.call::<()>(()) {
                    tracing::error!("Error in Timer handler:\n{err}");
                }
            }
        });

        Self {
            duration,
            task,
            stopped,
            dev_mode,
        }
    }
}

impl UserData for Timer {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("duration", |_, this| Ok(this.duration.as_millis()));
        fields.add_field_method_get("stopped", |_, this| Ok(this.stopped.get()));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        // Once `stopped` is true, the pending firing is guaranteed never to run (see execution
        // model rule 2) -- `.abort()` takes effect before the runtime gets a chance to resume
        // this task, since every Lua callback (including whatever called `stop()`) runs to
        // completion first. Also a no-op if the timer already fired naturally.
        methods.add_method("stop", |lua, this, _: ()| {
            if this.stopped.get() {
                if this.dev_mode {
                    log_noop(lua, "Timer:stop()");
                }
                return Ok(false);
            }

            this.task.abort();
            this.stopped.set(true);
            Ok(true)
        });
    }
}

pub struct Interval {
    task: AbortHandle,
    duration: Duration,
    interval_tx: async_channel::Sender<Duration>,
    stopped: Cell<bool>,
    dev_mode: bool,
}

enum Wake {
    Tick,
    DurationChanged(Option<Duration>),
}

impl Interval {
    pub fn new(duration: Duration, function: mlua::Function, dev_mode: bool) -> Self {
        let (interval_tx, interval_rx) = async_channel::unbounded();

        let task = spawn_abortable(async move {
            let mut period = duration;
            let mut last_tick = exec::now();
            let mut next = last_tick + period;
            // `None` once the `Interval` is dropped: nothing can change the duration any more,
            // but the interval keeps running.
            let mut interval_rx = Some(interval_rx);

            loop {
                let wake = match &interval_rx {
                    Some(rx) => {
                        futures_lite::future::or(
                            async {
                                exec::sleep_until(next).await;
                                Wake::Tick
                            },
                            async { Wake::DurationChanged(rx.recv().await.ok()) },
                        )
                        .await
                    }
                    None => {
                        exec::sleep_until(next).await;
                        Wake::Tick
                    }
                };

                match wake {
                    Wake::Tick => {
                        last_tick = next;
                        let now = exec::now();
                        next = if now > next + MISSED_TICK_TOLERANCE {
                            now + period
                        } else {
                            next + period
                        };

                        if let Err(err) = function.call::<()>(()) {
                            tracing::error!("Error in Interval handler:\n{err}");
                        }
                    }
                    Wake::DurationChanged(Some(duration)) => {
                        period = duration;
                        next = last_tick + period;
                    }
                    Wake::DurationChanged(None) => interval_rx = None,
                }
            }
        });

        Self {
            task,
            duration,
            interval_tx,
            stopped: Cell::new(false),
            dev_mode,
        }
    }
}

impl UserData for Interval {
    fn add_fields<F: UserDataFields<Self>>(fields: &mut F) {
        fields.add_field_method_get("duration", |_, this| Ok(this.duration.as_millis()));
        fields.add_field_method_get("stopped", |_, this| Ok(this.stopped.get()));
    }

    fn add_methods<M: UserDataMethods<Self>>(methods: &mut M) {
        methods.add_method("stop", |lua, this, _: ()| {
            if this.stopped.get() {
                if this.dev_mode {
                    log_noop(lua, "Interval:stop()");
                }
                return Ok(false);
            }

            this.task.abort();
            this.stopped.set(true);
            Ok(true)
        });

        methods.add_method_mut("set_duration", |lua, this, duration: f64| {
            let duration = crate::lua::millis::whole(duration, "duration")?;
            if duration == 0 {
                return Err(mlua::Error::runtime("`duration` must be non-zero"));
            }

            if this.stopped.get() {
                if this.dev_mode {
                    log_noop(lua, "Interval:set_duration()");
                }
                return Ok(false);
            }

            this.duration = Duration::from_millis(duration);
            this.interval_tx
                .try_send(this.duration)
                .map_err(|err| err.into_lua_err())?;

            Ok(true)
        });
    }
}
