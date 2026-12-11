//! Background task helpers.
//!
//! Sending an email is an outbound network call to a third-party relay. Doing
//! it inline in the request path means a slow relay holds an Actix worker and
//! slows the client's response — an amplifier a registration bot can exploit
//! for free. Dispatching the send to the runtime keeps the response latency
//! independent of the mail relay.

use std::future::Future;
use std::sync::{Arc, OnceLock};

use tokio::sync::Semaphore;

/// At most this many background tasks run at once; the rest wait for a
/// permit inside their spawned future instead of opening unbounded
/// outbound connections at a slow relay. The call sites are already
/// rate-limited (registration, recovery), so the wait queue stays short.
pub const BACKGROUND_CONCURRENCY_LIMIT: usize = 8;

fn background_semaphore() -> &'static Arc<Semaphore> {
    static SEMAPHORE: OnceLock<Arc<Semaphore>> = OnceLock::new();
    SEMAPHORE.get_or_init(|| Arc::new(Semaphore::new(BACKGROUND_CONCURRENCY_LIMIT)))
}

/// Run a task on the Actix runtime without awaiting it in the request path.
///
/// The task owns its data (it must be `Send + 'static`); failures are the
/// task's own responsibility — log them there, because nobody awaits the
/// result. At most [`BACKGROUND_CONCURRENCY_LIMIT`] tasks run at once.
pub fn spawn_background<F>(task: F)
where
    F: Future<Output = ()> + Send + 'static,
{
    actix_web::rt::spawn(async move {
        let semaphore = background_semaphore().clone();
        let _permit = semaphore.acquire().await.ok();
        task.await;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    #[actix_web::test]
    async fn spawned_task_runs_on_the_runtime() {
        let finished = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&finished);

        spawn_background(async move {
            flag.store(true, Ordering::SeqCst);
        });

        // The task is scheduled, not awaited: poll on a real deadline.
        // A yield-only loop starves under parallel test load (the task
        // shares the runtime with hundreds of other tests and may also
        // wait for a semaphore permit behind the bounded-work test).
        for _ in 0..500 {
            if finished.load(Ordering::SeqCst) {
                break;
            }
            actix_web::rt::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert!(
            finished.load(Ordering::SeqCst),
            "the spawned task must execute on the Actix runtime"
        );
    }

    #[actix_web::test]
    async fn concurrent_background_work_is_bounded() {
        use std::sync::atomic::{AtomicUsize, Ordering as AtomicOrdering};

        let current = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let finished = Arc::new(AtomicUsize::new(0));

        for _ in 0..20 {
            let current = Arc::clone(&current);
            let peak = Arc::clone(&peak);
            let finished = Arc::clone(&finished);
            spawn_background(async move {
                let inside = current.fetch_add(1, AtomicOrdering::SeqCst) + 1;
                peak.fetch_max(inside, AtomicOrdering::SeqCst);
                actix_web::rt::time::sleep(std::time::Duration::from_millis(25)).await;
                current.fetch_sub(1, AtomicOrdering::SeqCst);
                finished.fetch_add(1, AtomicOrdering::SeqCst);
            });
        }

        for _ in 0..200 {
            if finished.load(AtomicOrdering::SeqCst) == 20 {
                break;
            }
            actix_web::rt::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        assert_eq!(finished.load(AtomicOrdering::SeqCst), 20, "every task runs");
        assert!(
            peak.load(AtomicOrdering::SeqCst) <= BACKGROUND_CONCURRENCY_LIMIT,
            "at most {BACKGROUND_CONCURRENCY_LIMIT} background tasks run at once, saw {}",
            peak.load(AtomicOrdering::SeqCst)
        );
    }

    #[actix_web::test]
    async fn spawning_does_not_panic_for_a_failing_task() {
        // The task's outcome is its own business — the dispatcher never
        // propagates it, so a failed send cannot break the request that
        // triggered it.
        spawn_background(async {
            panic!("task failure stays inside the task");
        });

        actix_web::rt::task::yield_now().await;
    }
}
