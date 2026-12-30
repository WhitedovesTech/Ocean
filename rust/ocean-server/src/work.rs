//! Blocking work leaves the single runtime thread here, with limits.

use std::sync::{Arc, LazyLock};

use tokio::sync::Semaphore;

/// Reads, searches, encoding and file serving.
const HEAVY_JOBS: usize = 4;
/// Sign-in and authorization, which must not queue behind heavy reads.
const AUTH_JOBS: usize = 4;

static HEAVY: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(HEAVY_JOBS)));
static AUTH: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(AUTH_JOBS)));

/// `None` only if the job could not finish.
pub async fn heavy<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    run(HEAVY.clone(), job).await
}

pub async fn auth<T: Send + 'static>(job: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    run(AUTH.clone(), job).await
}

async fn run<T: Send + 'static>(
    limit: Arc<Semaphore>,
    job: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let permit = limit.acquire_owned().await.ok()?;
    tokio::task::spawn_blocking(move || {
        // Held by the job itself: a caller that gives up does not free the slot
        // while the work is still running.
        let result = job();
        drop(permit);
        result
    })
    .await
    .ok()
}
