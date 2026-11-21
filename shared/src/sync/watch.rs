//! A single-value channel that keeps only the latest value: receivers see the current value
//! and can wait for it to change. Mirrors the parts of `tokio::sync::watch` this workspace uses,
//! with the same names and semantics, on `event-listener` so it awaits on any executor.

use std::ops::Deref;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock, RwLockReadGuard};

use event_listener::{Event, listener};

struct Shared<T> {
    value: RwLock<T>,
    /// Bumped on every send. A receiver has seen a change when its own copy differs.
    version: AtomicU64,
    senders: AtomicUsize,
    receivers: AtomicUsize,
    /// Set once the last sender is dropped.
    closed: AtomicBool,
    /// Notified on every send and when the last sender goes (wakes `Receiver::changed`).
    value_changed: Event,
    /// Notified when the last receiver goes (wakes `Sender::closed`).
    receivers_gone: Event,
}

impl<T> Shared<T> {
    fn read(&self) -> RwLockReadGuard<'_, T> {
        self.value
            .read()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

/// Creates a channel holding `init`. Receivers start having "seen" it: `changed` waits for the
/// next send.
pub fn channel<T>(init: T) -> (Sender<T>, Receiver<T>) {
    let shared = Arc::new(Shared {
        value: RwLock::new(init),
        version: AtomicU64::new(0),
        senders: AtomicUsize::new(1),
        receivers: AtomicUsize::new(1),
        closed: AtomicBool::new(false),
        value_changed: Event::new(),
        receivers_gone: Event::new(),
    });
    (
        Sender {
            shared: shared.clone(),
        },
        Receiver { shared, seen: 0 },
    )
}

/// A borrow of the current value. Holds a read lock: drop it before awaiting or sending.
pub struct Ref<'a, T> {
    guard: RwLockReadGuard<'a, T>,
    has_changed: bool,
}

impl<T> Ref<'_, T> {
    /// Whether this value was new to the receiver that borrowed it. Always false from a
    /// [`Sender::borrow`] or [`Receiver::borrow`].
    pub fn has_changed(&self) -> bool {
        self.has_changed
    }
}

impl<T> Deref for Ref<'_, T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.guard
    }
}

pub mod error {
    use std::fmt;

    /// The value could not be sent because every receiver is gone. Carries the value back.
    #[derive(PartialEq, Eq, Clone, Copy)]
    pub struct SendError<T>(pub T);

    impl<T> fmt::Debug for SendError<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("SendError").finish_non_exhaustive()
        }
    }

    impl<T> fmt::Display for SendError<T> {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("channel closed")
        }
    }

    impl<T> std::error::Error for SendError<T> {}

    /// Every sender is gone, so the value will never change again.
    #[derive(Debug, PartialEq, Eq, Clone, Copy)]
    pub struct RecvError;

    impl fmt::Display for RecvError {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.write_str("channel closed")
        }
    }

    impl std::error::Error for RecvError {}
}

use error::{RecvError, SendError};

pub struct Sender<T> {
    shared: Arc<Shared<T>>,
}

impl<T> Sender<T> {
    /// Replaces the value and notifies receivers. Fails (and leaves the value alone) if there are
    /// none.
    pub fn send(&self, value: T) -> Result<(), SendError<T>> {
        if self.shared.receivers.load(Ordering::Acquire) == 0 {
            return Err(SendError(value));
        }
        self.send_replace(value);
        Ok(())
    }

    /// Replaces the value whether or not anyone is listening, notifies receivers, and returns the
    /// old value.
    pub fn send_replace(&self, value: T) -> T {
        let mut old = Some(value);
        self.send_modify(|current| std::mem::swap(current, old.as_mut().unwrap()));
        old.unwrap()
    }

    /// Modifies the value in place and notifies receivers.
    pub fn send_modify(&self, modify: impl FnOnce(&mut T)) {
        self.send_if_modified(|value| {
            modify(value);
            true
        });
    }

    /// Modifies the value in place, notifying receivers only if `modify` returns true.
    pub fn send_if_modified(&self, modify: impl FnOnce(&mut T) -> bool) -> bool {
        let modified = {
            let mut value = self
                .shared
                .value
                .write()
                .unwrap_or_else(|poison| poison.into_inner());
            let modified = modify(&mut value);
            if modified {
                self.shared.version.fetch_add(1, Ordering::AcqRel);
            }
            modified
        };
        if modified {
            self.shared.value_changed.notify(usize::MAX);
        }
        modified
    }

    pub fn borrow(&self) -> Ref<'_, T> {
        Ref {
            guard: self.shared.read(),
            has_changed: false,
        }
    }

    /// A new receiver that has seen the current value.
    pub fn subscribe(&self) -> Receiver<T> {
        self.shared.receivers.fetch_add(1, Ordering::AcqRel);
        Receiver {
            seen: self.shared.version.load(Ordering::Acquire),
            shared: self.shared.clone(),
        }
    }

    pub fn receiver_count(&self) -> usize {
        self.shared.receivers.load(Ordering::Acquire)
    }

    pub fn is_closed(&self) -> bool {
        self.receiver_count() == 0
    }

    /// Resolves once every receiver is gone.
    pub async fn closed(&self) {
        loop {
            if self.is_closed() {
                return;
            }
            listener!(self.shared.receivers_gone => gone);
            if self.is_closed() {
                return;
            }
            gone.await;
        }
    }
}

impl<T> Clone for Sender<T> {
    fn clone(&self) -> Self {
        self.shared.senders.fetch_add(1, Ordering::AcqRel);
        Self {
            shared: self.shared.clone(),
        }
    }
}

impl<T> Drop for Sender<T> {
    fn drop(&mut self) {
        if self.shared.senders.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.shared.closed.store(true, Ordering::Release);
            self.shared.value_changed.notify(usize::MAX);
        }
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Sender<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Sender")
            .field("value", &*self.borrow())
            .finish()
    }
}

pub struct Receiver<T> {
    shared: Arc<Shared<T>>,
    seen: u64,
}

impl<T> Receiver<T> {
    /// The current value, without marking it seen.
    pub fn borrow(&self) -> Ref<'_, T> {
        Ref {
            guard: self.shared.read(),
            has_changed: false,
        }
    }

    /// The current value, marking it seen.
    pub fn borrow_and_update(&mut self) -> Ref<'_, T> {
        let guard = self.shared.read();
        // Read under the lock, so the version matches the value borrowed.
        let version = self.shared.version.load(Ordering::Acquire);
        let has_changed = version != self.seen;
        self.seen = version;
        Ref { guard, has_changed }
    }

    /// Whether there's a value this receiver hasn't seen. Errors once every sender is gone.
    pub fn has_changed(&self) -> Result<bool, RecvError> {
        if self.shared.closed.load(Ordering::Acquire) {
            return Err(RecvError);
        }
        Ok(self.shared.version.load(Ordering::Acquire) != self.seen)
    }

    pub fn mark_unchanged(&mut self) {
        self.seen = self.shared.version.load(Ordering::Acquire);
    }

    pub fn mark_changed(&mut self) {
        self.seen = self.shared.version.load(Ordering::Acquire).wrapping_sub(1);
    }

    /// Waits for a value this receiver hasn't seen, and marks it seen. Errors once every sender
    /// is gone (an unseen value from before that still returns `Ok` first).
    pub async fn changed(&mut self) -> Result<(), RecvError> {
        loop {
            if let Some(result) = self.check_changed() {
                return result;
            }
            let shared = self.shared.clone();
            listener!(shared.value_changed => changed);
            if let Some(result) = self.check_changed() {
                return result;
            }
            changed.await;
        }
    }

    fn check_changed(&mut self) -> Option<Result<(), RecvError>> {
        let version = self.shared.version.load(Ordering::Acquire);
        if version != self.seen {
            self.seen = version;
            return Some(Ok(()));
        }
        if self.shared.closed.load(Ordering::Acquire) {
            return Some(Err(RecvError));
        }
        None
    }

    /// Waits until the value satisfies `condition` (checking the current one first), marks it
    /// seen and returns it.
    pub async fn wait_for(
        &mut self,
        mut condition: impl FnMut(&T) -> bool,
    ) -> Result<Ref<'_, T>, RecvError> {
        loop {
            {
                let current = self.borrow_and_update();
                if condition(&current) {
                    break;
                }
            }
            self.changed().await?;
        }
        Ok(self.borrow_and_update())
    }

    /// Whether this and `other` watch the same channel.
    pub fn same_channel(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }
}

impl<T> Clone for Receiver<T> {
    fn clone(&self) -> Self {
        self.shared.receivers.fetch_add(1, Ordering::AcqRel);
        Self {
            shared: self.shared.clone(),
            seen: self.seen,
        }
    }
}

impl<T> Drop for Receiver<T> {
    fn drop(&mut self) {
        if self.shared.receivers.fetch_sub(1, Ordering::AcqRel) == 1 {
            self.shared.receivers_gone.notify(usize::MAX);
        }
    }
}

impl<T: std::fmt::Debug> std::fmt::Debug for Receiver<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Receiver")
            .field("value", &*self.borrow())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_lite::future::block_on;

    #[test]
    fn changed_waits_for_a_send_and_marks_it_seen() {
        let (tx, mut rx) = channel(0);
        assert_eq!(rx.has_changed(), Ok(false));
        tx.send(1).unwrap();
        assert_eq!(rx.has_changed(), Ok(true));
        block_on(rx.changed()).unwrap();
        assert_eq!(*rx.borrow(), 1);
        assert_eq!(rx.has_changed(), Ok(false));
    }

    #[test]
    fn changed_wakes_from_another_thread() {
        let (tx, mut rx) = channel(0);
        let sender = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(20));
            tx.send(5).unwrap();
            tx
        });
        block_on(rx.changed()).unwrap();
        assert_eq!(*rx.borrow_and_update(), 5);
        drop(sender.join().unwrap());
        assert_eq!(block_on(rx.changed()), Err(RecvError));
    }

    #[test]
    fn an_unseen_value_is_still_reported_after_the_sender_goes() {
        let (tx, mut rx) = channel(0);
        tx.send(1).unwrap();
        drop(tx);
        assert_eq!(block_on(rx.changed()), Ok(()));
        assert_eq!(block_on(rx.changed()), Err(RecvError));
    }

    #[test]
    fn send_fails_with_no_receivers_but_send_replace_does_not() {
        let (tx, rx) = channel(0);
        drop(rx);
        assert_eq!(tx.send(1), Err(SendError(1)));
        assert_eq!(tx.send_replace(2), 0);
        assert_eq!(*tx.borrow(), 2);
        block_on(tx.closed());
    }

    #[test]
    fn subscribers_start_having_seen_the_current_value() {
        let (tx, _rx) = channel(0);
        tx.send(1).unwrap();
        let mut late = tx.subscribe();
        assert_eq!(late.has_changed(), Ok(false));
        assert!(!late.borrow_and_update().has_changed());
    }

    #[test]
    fn wait_for_checks_the_current_value_first() {
        let (tx, mut rx) = channel(3);
        assert_eq!(*block_on(rx.wait_for(|v| *v == 3)).unwrap(), 3);
        drop(tx);
        assert_eq!(block_on(rx.wait_for(|v| *v == 4)).err(), Some(RecvError));
    }
}
