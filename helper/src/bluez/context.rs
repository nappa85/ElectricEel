//! Cancellation and deadlines. An operation checks its [`Context`] at every
//! wait, so it can clean up (abort a connect, stop a scan) before it returns;
//! dropping its future instead would skip that.
use std::future::Future;
use std::time::{Duration, Instant};

use tokio_util::sync::CancellationToken;

use super::error::Error;
use crate::rt;

/// What bounds an operation: a cancellation token and a deadline. An
/// operation's token is a child of its session's, so that stopping the
/// session cancels it too. Without one (cleanup), the token is a fresh one
/// that nobody cancels.
#[derive(Clone)]
pub(crate) struct Context {
    token: CancellationToken,
    deadline: Option<Instant>,
}

impl Context {
    pub(crate) fn new(token: &CancellationToken, timeout: Duration) -> Self {
        Self {
            token: token.clone(),
            deadline: Instant::now().checked_add(timeout),
        }
    }

    /// Only a deadline: for cleanup, which must run after a cancellation.
    pub(crate) fn timeout(timeout: Duration) -> Self {
        Self::new(&CancellationToken::new(), timeout)
    }

    /// The same cancellation with a deadline at most `timeout` away.
    pub(crate) fn within(&self, timeout: Duration) -> Self {
        let deadline = Instant::now().checked_add(timeout);
        Self {
            token: self.token.clone(),
            deadline: match (self.deadline, deadline) {
                (Some(ours), Some(new)) => Some(ours.min(new)),
                (ours, new) => ours.or(new),
            },
        }
    }

    pub(crate) fn remaining(&self) -> Duration {
        self.deadline.map_or(Duration::MAX, |deadline| {
            deadline.saturating_duration_since(Instant::now())
        })
    }

    /// Why the operation must end now, if it must.
    pub(crate) fn check(&self) -> Result<(), Error> {
        if self.token.is_cancelled() {
            Err(Error::Cancelled)
        } else if self.remaining().is_zero() {
            Err(Error::TimedOut)
        } else {
            Ok(())
        }
    }

    /// Waits for a cancellation, whatever the deadline.
    pub(crate) async fn cancelled(&self) {
        self.token.cancelled().await;
    }

    async fn ended(&self) -> Error {
        let deadline = rt::sleep_until(self.deadline);
        tokio::select! {
            biased;
            () = self.token.cancelled() => Error::Cancelled,
            () = deadline => Error::TimedOut,
        }
    }

    /// Runs `future` unless the operation must end first.
    pub(crate) async fn run<T>(&self, future: impl Future<Output = T>) -> Result<T, Error> {
        self.check()?;
        tokio::select! {
            biased;
            value = future => Ok(value),
            error = self.ended() => Err(error),
        }
    }

    pub(crate) async fn sleep(&self, duration: Duration) -> Result<(), Error> {
        self.run(tokio::time::sleep(duration)).await
    }
}
