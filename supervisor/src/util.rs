//! Small async helpers shared by the supervisor's modules.

use std::future::Future;
use std::time::Duration;

use futures_lite::FutureExt;

/// Resolves to `None` if `fut` has not finished within `dur`. The future is dropped (cancelled)
/// at that point, so it must be cancellation-safe.
pub async fn timeout<T>(dur: Duration, fut: impl Future<Output = T>) -> Option<T> {
    async { Some(fut.await) }
        .or(async {
            smol::Timer::after(dur).await;
            None
        })
        .await
}

/// Receives from `rx`, or never resolves once it is closed, so that a race against it keeps
/// waiting on its other branches (tokio's `Some(x) = rx.recv()` select pattern did the same).
/// Cancellation-safe, like `Receiver::recv`.
pub async fn recv_or_pending<T>(rx: &async_channel::Receiver<T>) -> T {
    match rx.recv().await {
        Ok(value) => value,
        Err(_) => std::future::pending().await,
    }
}
