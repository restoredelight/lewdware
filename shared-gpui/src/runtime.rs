//! Where the apps' background async work runs: smol's global executor, off the UI thread.
//!
//! Nothing here is tied to a runtime any more -- `shared::ipc`, the pack editor's pipeline and the
//! update check are all plain futures (smol ecosystem) -- so a gpui task can await them directly.
//! These helpers stay for work that should run *off* the UI thread, and to turn a panic in it
//! into an error rather than taking the UI down.

use std::future::Future;
use std::panic::AssertUnwindSafe;

use futures_lite::FutureExt;

fn panic_message(payload: Box<dyn std::any::Any + Send>) -> anyhow::Error {
    let message = payload
        .downcast_ref::<&str>()
        .map(|s| s.to_string())
        .or_else(|| payload.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "unknown panic".to_string());
    anyhow::anyhow!("background task failed: {message}")
}

/// Runs `future` on the background executor and resolves to its output. A panic inside it is
/// reported as an error rather than propagated into the UI thread.
pub async fn run<F>(future: F) -> anyhow::Result<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    smol::spawn(AssertUnwindSafe(future).catch_unwind())
        .await
        .map_err(panic_message)
}

/// Starts `future` on the background executor and leaves it running.
pub fn spawn<F>(future: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    smol::spawn(future).detach();
}

/// Runs blocking work (file IO, SQLite) off the UI thread.
pub async fn blocking<F, R>(work: F) -> anyhow::Result<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    blocking::unblock(move || std::panic::catch_unwind(AssertUnwindSafe(work)))
        .await
        .map_err(panic_message)
}

/// Runs `future` to completion, blocking this thread. For startup, before gpui's own loop exists.
pub fn block_on<F: Future>(future: F) -> F::Output {
    smol::block_on(future)
}
