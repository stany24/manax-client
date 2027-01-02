//! The tokio runtime the network and decoding run on. The UI state lives on the Slint thread: work is started from
//! `slint::spawn_local` futures, which await these and come back to the UI thread with the result.

use std::future::Future;
use std::sync::{Arc, OnceLock};

use tokio::runtime::{Builder, Runtime};
use tokio::sync::Semaphore;

fn runtime() -> &'static Runtime {
    static RUNTIME: OnceLock<Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        // Each thread that allocates gets its own glibc arena, which keeps the memory freed by decoding: one worker
        // per core (32 here) held over 200 MB. The permits below bound the decoding anyway.
        Builder::new_multi_thread()
            .worker_threads(4)
            .max_blocking_threads(12)
            .enable_all()
            .thread_name("manax-worker")
            .build()
            .expect("could not start the tokio runtime")
    })
}

/// Runs a future on the runtime; its output comes back to the awaiting (UI) future.
pub async fn background<F>(future: F) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    runtime().spawn(future).await.expect("background task panicked")
}

/// Runs a future on the runtime without waiting for it.
pub fn detach(future: impl Future<Output = ()> + Send + 'static) {
    drop(runtime().spawn(future));
}

/// Runs CPU work (decoding, resizing) on the blocking pool. Awaited from the UI thread too, which is outside the
/// runtime: the pool is asked of the runtime, not of the current one.
pub async fn compute<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static) -> R {
    runtime().spawn_blocking(work).await.expect("computation panicked")
}

/// [`compute`], `None` when the work panicked: for a run, which tells it.
pub async fn try_compute<R: Send + 'static>(work: impl FnOnce() -> R + Send + 'static) -> Option<R> {
    runtime().spawn_blocking(work).await.ok()
}

/// Bounds the posters fetched and decoded at once.
pub fn poster_permits() -> Arc<Semaphore> {
    static PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PERMITS.get_or_init(|| Arc::new(Semaphore::new(8))).clone()
}

/// Bounds the pages fetched and decoded at once; the server rate-limits pages per address.
pub fn page_permits() -> Arc<Semaphore> {
    static PERMITS: OnceLock<Arc<Semaphore>> = OnceLock::new();
    PERMITS.get_or_init(|| Arc::new(Semaphore::new(4))).clone()
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use super::compute;

    #[test]
    fn compute_is_awaited_outside_the_runtime() {
        let mut future = pin!(compute(|| 7));
        let mut context = Context::from_waker(Waker::noop());
        let value = loop {
            if let Poll::Ready(value) = future.as_mut().poll(&mut context) {
                break value;
            }
            std::thread::yield_now();
        };
        assert_eq!(value, 7);
    }
}
