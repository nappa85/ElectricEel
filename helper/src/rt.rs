//! The process's async runtime: one Tokio runtime, made on first use, whose
//! two workers run all of the app's work as tasks (BLE executor, UI control
//! loop, `BlueZ` signal pump, watcher, links, presence controller and session
//! maintenance, CPU lease, unlock watch) and the tasks zbus spawns for its
//! connections.
//!
//! Also here: what several modules share on top of it.
//! - [`block_on`] for the synchronous edge: `Drop`s that wait for a task's
//!   cleanup, on any thread.
//! - [`blocking`], for the blocking calls async code makes.
//! - [`Timer`], the presence clock's timer.
//! - [`take_permit`], dropping a stored `Notify` wake-up.
//! - [`if_some`], a `select!` branch for what may not be going on, and
//!   [`sleep_until`] for a deadline that may not be set.
//! - [`StoppedOnDrop`], a task its owner cancels and waits for when dropped.
use std::future::Future;
use std::pin::{pin, Pin};
use std::sync::LazyLock;
use std::task::{Context, Poll};
use std::time::{Duration, Instant};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;

/// Two workers: one can wait on a slow D-Bus peer while the other drives the
/// drivers. Idle workers park without waking the phone.
const WORKERS: usize = 2;

static RUNTIME: LazyLock<tokio::runtime::Runtime> = LazyLock::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(WORKERS)
        .thread_name("eel-tokio")
        .enable_all()
        .build()
        .expect("the async runtime starts")
});

pub(crate) fn handle() -> &'static tokio::runtime::Handle {
    RUNTIME.handle()
}

/// Spawns `future` as a task of the app's runtime.
pub(crate) fn spawn<F>(future: F) -> tokio::task::JoinHandle<F::Output>
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    handle().spawn(future)
}

/// Runs `future` to completion on the calling thread: for synchronous code
/// that must wait for async work, such as a `Drop`. Works on any thread.
/// Outside the runtime it drives the future there. On the runtime, as
/// `tokio-async-drop` does, it first hands the thread's other tasks over
/// (`block_in_place`: a worker is started in its place), then drives the
/// future on it, so a value may be dropped on a worker too.
pub(crate) fn block_on<F>(future: F) -> F::Output
where
    F: Future + Send,
    F::Output: Send,
{
    let Ok(current) = tokio::runtime::Handle::try_current() else {
        return handle().block_on(future);
    };
    // A test's own single-threaded runtime cannot hand its thread over:
    // wait on a thread of its own, outside it.
    #[cfg(test)]
    if on_test_runtime() {
        return std::thread::scope(|scope| {
            scope
                .spawn(|| handle().block_on(future))
                .join()
                .expect("blocked-on future panicked")
        });
    }
    tokio::task::block_in_place(|| current.block_on(future))
}

/// A task that is cancelled, and waited for ([`block_on`]), when this is
/// dropped, on whatever thread.
pub(crate) struct StoppedOnDrop {
    stop: CancellationToken,
    task: tokio::task::JoinHandle<()>,
}

impl StoppedOnDrop {
    /// Spawns what `body` makes of the token this cancels.
    pub(crate) fn spawn<F>(body: impl FnOnce(CancellationToken) -> F) -> Self
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let stop = CancellationToken::new();
        let task = handle().spawn(body(stop.clone()));
        Self { stop, task }
    }
}

impl Drop for StoppedOnDrop {
    fn drop(&mut self) {
        self.stop.cancel();
        let _ = block_on(&mut self.task);
    }
}

/// Sleeps until `deadline`, or forever without one: a `select!` branch for
/// a deadline that may not be set.
pub(crate) async fn sleep_until(deadline: Option<Instant>) {
    if_some(deadline.map(|at| tokio::time::sleep_until(at.into()))).await;
}

/// Awaits `future` if there is one, and never finishes without: a
/// `select!` branch for something that may not be going on.
pub(crate) async fn if_some<F: Future>(future: Option<F>) -> F::Output {
    match future {
        Some(future) => future.await,
        None => std::future::pending().await,
    }
}

/// Takes the wake-up `notify` has stored, if any: what a `try_recv` on a
/// channel of capacity one would drop.
pub(crate) fn take_permit(notify: &Notify) -> bool {
    pin!(notify.notified()).enable()
}

/// Blocking work (the key vault, files) from async code: on a runtime
/// worker, its other tasks are handed over meanwhile; elsewhere it just runs.
pub(crate) fn blocking<T>(work: impl FnOnce() -> T) -> T {
    // A test's own single-threaded runtime has no other worker to hand
    // tasks to.
    #[cfg(test)]
    if on_test_runtime() {
        return work();
    }
    tokio::task::block_in_place(work)
}

/// Whether this runs on a test's own single-threaded runtime
/// ([`test_block_on`], under Miri), which cannot hand its thread over.
#[cfg(test)]
fn on_test_runtime() -> bool {
    tokio::runtime::Handle::try_current().is_ok_and(|current| {
        current.runtime_flavor() == tokio::runtime::RuntimeFlavor::CurrentThread
    })
}

/// [`block_on`] for tests. Under Miri, on a runtime of the test's own, on
/// its thread: the shared runtime's workers outlive the test, which Miri
/// reports. A test whose work runs on the shared runtime's tasks still
/// starts it.
#[cfg(test)]
pub(crate) fn test_block_on<F>(future: F) -> F::Output
where
    F: Future + Send,
    F::Output: Send,
{
    if cfg!(miri) {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .expect("a test runtime")
            .block_on(future)
    } else {
        block_on(future)
    }
}

/// The presence clock's timer (`clock::Clock::timer`): kept in the
/// watcher's state, and never firing on the frozen clock of the tests.
/// Unpin, so it can be polled in place. An optional wait elsewhere is
/// [`sleep_until`] or [`if_some`].
#[must_use = "a timer does nothing unless polled"]
pub(crate) struct Timer(Option<Pin<Box<tokio::time::Sleep>>>);

impl Timer {
    /// Fires after `duration`.
    pub(crate) fn after(duration: Duration) -> Self {
        Self(Some(Box::pin(tokio::time::sleep(duration))))
    }

    /// Never fires.
    #[cfg(test)]
    pub(crate) fn never() -> Self {
        Self(None)
    }
}

impl Future for Timer {
    type Output = ();

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<()> {
        match &mut self.0 {
            Some(sleep) => sleep.as_mut().poll(cx),
            None => Poll::Pending,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg_attr(miri, ignore = "needs the async runtime, see docs/verification.md")]
    #[test]
    fn a_timer_fires_once_unless_it_never_does() {
        let fired = block_on(async {
            let started = Instant::now();
            let mut timer = Timer::after(Duration::from_millis(20));
            (&mut timer).await;
            started.elapsed()
        });
        assert!(fired >= Duration::from_millis(20));
        let never = block_on(async {
            tokio::select! {
                () = Timer::never() => "never",
                () = Timer::after(Duration::from_millis(5)) => "after",
            }
        });
        assert_eq!(never, "after");
    }
}
