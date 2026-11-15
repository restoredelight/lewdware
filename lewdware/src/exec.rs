//! The engine's single-threaded async context: a smol [`LocalExecutor`] and the clock its timers
//! run on, both per thread.
//!
//! The Lua thread (and the media manager's thread) installs an executor with [`enter`] and drives
//! it with [`run`]; code running there spawns onto it with [`spawn_local`] and waits with
//! [`sleep`]/[`sleep_until`], reading time from [`now`]. Tests install a [`ManualClock`] instead
//! of the real one, so timers fire only when the test advances time (see
//! `lua::tests::harness::Harness::advance`) -- and fire exactly in deadline order, however they
//! were armed.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::rc::Rc;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use smol::{LocalExecutor, Task};

thread_local! {
    static EXECUTOR: RefCell<Option<Rc<LocalExecutor<'static>>>> = const { RefCell::new(None) };
    static CLOCK: RefCell<Option<Rc<ManualClock>>> = const { RefCell::new(None) };
}

/// Installs a fresh executor for this thread, replacing any earlier one, and returns it.
pub fn enter() -> Rc<LocalExecutor<'static>> {
    let executor = Rc::new(LocalExecutor::new());
    EXECUTOR.with(|cell| *cell.borrow_mut() = Some(executor.clone()));
    executor
}

/// Removes this thread's executor, dropping (and so cancelling) every task still on it once the
/// last other reference to it goes.
pub fn leave() {
    EXECUTOR.with(|cell| cell.borrow_mut().take());
}

/// Runs `future` on this thread's executor (see [`enter`]) to completion, running spawned tasks
/// alongside it.
pub fn run<T>(future: impl Future<Output = T>) -> T {
    let executor = EXECUTOR
        .with(|cell| cell.borrow().clone())
        .expect("exec::run called with no executor entered on this thread");
    smol::block_on(executor.run(future))
}

/// Runs every task on this thread's executor that can make progress, until none can. For tests,
/// which drive the executor by hand between steps rather than through [`run`].
#[cfg_attr(not(test), allow(dead_code))]
pub fn run_until_idle() {
    let executor = EXECUTOR
        .with(|cell| cell.borrow().clone())
        .expect("exec::run_until_idle called with no executor entered on this thread");
    while executor.try_tick() {}
}

/// Spawns `future` onto this thread's executor. Dropping the returned task cancels it; call
/// `.detach()` to let it run on its own.
pub fn spawn_local<T: 'static>(future: impl Future<Output = T> + 'static) -> Task<T> {
    EXECUTOR.with(|cell| {
        cell.borrow()
            .as_ref()
            .expect("exec::spawn_local called with no executor entered on this thread")
            .spawn(future)
    })
}

/// The current time on this thread's clock: real time, unless a test installed a
/// [`ManualClock`].
pub fn now() -> Instant {
    CLOCK.with(|cell| match &*cell.borrow() {
        Some(clock) => clock.now(),
        None => Instant::now(),
    })
}

pub async fn sleep(duration: Duration) {
    sleep_until(now() + duration).await;
}

pub async fn sleep_until(deadline: Instant) {
    let clock = CLOCK.with(|cell| cell.borrow().clone());
    match clock {
        None => {
            smol::Timer::at(deadline).await;
        }
        Some(clock) => {
            ManualSleep {
                clock,
                deadline,
                key: None,
            }
            .await
        }
    }
}

/// A clock that only moves when told to. Installed per thread with [`ManualClock::install`].
pub struct ManualClock {
    origin: Instant,
    elapsed: Cell<Duration>,
    next_id: Cell<u64>,
    sleepers: RefCell<BTreeMap<(Instant, u64), Waker>>,
}

#[cfg_attr(not(test), allow(dead_code))]
impl ManualClock {
    /// Installs a manual clock for this thread, starting at the real current time.
    pub fn install() -> Rc<Self> {
        let clock = Rc::new(Self {
            origin: Instant::now(),
            elapsed: Cell::new(Duration::ZERO),
            next_id: Cell::new(0),
            sleepers: RefCell::new(BTreeMap::new()),
        });
        CLOCK.with(|cell| *cell.borrow_mut() = Some(clock.clone()));
        clock
    }

    /// This thread's manual clock, if [`install`](Self::install) put one in place.
    pub fn current() -> Option<Rc<Self>> {
        CLOCK.with(|cell| cell.borrow().clone())
    }

    pub fn now(&self) -> Instant {
        self.origin + self.elapsed.get()
    }

    /// Moves time forward by `duration`, stopping at every deadline on the way to run the tasks
    /// it wakes (see [`run_until_idle`]) -- so a timer armed by an earlier one firing still fires
    /// in order within the same advance.
    pub fn advance(&self, duration: Duration) {
        let target = self.now() + duration;
        run_until_idle();
        while let Some(deadline) = self.next_deadline().filter(|deadline| *deadline <= target) {
            self.set(deadline);
            run_until_idle();
        }
        self.set(target);
        run_until_idle();
    }

    /// The earliest deadline anything is sleeping until, if any.
    pub fn next_deadline(&self) -> Option<Instant> {
        self.sleepers
            .borrow()
            .keys()
            .next()
            .map(|(deadline, _)| *deadline)
    }

    /// Moves the clock to `instant` (never backwards) and wakes everything due by then, earliest
    /// first. The caller then runs the executor so the woken tasks actually run.
    pub fn set(&self, instant: Instant) {
        if instant > self.now() {
            self.elapsed.set(instant - self.origin);
        }
        let now = self.now();
        let due: Vec<Waker> = {
            let mut sleepers = self.sleepers.borrow_mut();
            let later = sleepers.split_off(&(now, u64::MAX));
            std::mem::replace(&mut *sleepers, later)
                .into_values()
                .collect()
        };
        for waker in due {
            waker.wake();
        }
    }
}

struct ManualSleep {
    clock: Rc<ManualClock>,
    deadline: Instant,
    key: Option<(Instant, u64)>,
}

impl Future for ManualSleep {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        if self.clock.now() >= self.deadline {
            if let Some(key) = self.key.take() {
                self.clock.sleepers.borrow_mut().remove(&key);
            }
            return Poll::Ready(());
        }
        let key = match self.key {
            Some(key) => key,
            None => {
                let id = self.clock.next_id.get();
                self.clock.next_id.set(id + 1);
                let key = (self.deadline, id);
                self.key = Some(key);
                key
            }
        };
        self.clock
            .sleepers
            .borrow_mut()
            .insert(key, cx.waker().clone());
        Poll::Pending
    }
}

impl Drop for ManualSleep {
    fn drop(&mut self) {
        if let Some(key) = self.key {
            self.clock.sleepers.borrow_mut().remove(&key);
        }
    }
}

/// Runs a test body with a fresh executor on this thread (and the real clock), for tests of
/// code that spawns with [`spawn_local`] but doesn't care about time. Lua-level tests use
/// `lua::tests::harness::run_test`, which adds a [`ManualClock`].
#[cfg(test)]
pub fn run_test<T>(body: impl Future<Output = T>) -> T {
    let _executor = enter();
    let output = smol::block_on(body);
    leave();
    output
}
