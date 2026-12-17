//! Cancellation and deadlines. An operation checks its [`Context`] at every
//! wait, so it can clean up (abort a connect, stop a scan) before it returns;
//! dropping its future instead would skip that.
use std::future::Future;
use std::time::{Duration, Instant};

use super::error::Error;

/// Cancels every [`Context`] made from it, also when dropped.
pub(crate) struct Canceller(async_channel::Sender<()>);

/// The waiting side of a [`Canceller`].
#[derive(Clone)]
pub(crate) struct Token(async_channel::Receiver<()>);

impl Canceller {
    pub(crate) fn new() -> (Self, Token) {
        let (sender, receiver) = async_channel::bounded(1);
        (Self(sender), Token(receiver))
    }

    pub(crate) fn cancel(&self) {
        self.0.close();
    }
}

impl Token {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.0.is_closed()
    }

    pub(crate) async fn cancelled(&self) {
        // Nothing is ever sent: this ends when the channel closes.
        let _ = self.0.recv().await;
    }
}

/// What bounds an operation: up to two cancellation tokens and a deadline.
#[derive(Clone, Default)]
pub(crate) struct Context {
    tokens: Vec<Token>,
    deadline: Option<Instant>,
}

impl Context {
    pub(crate) fn new(tokens: &[&Token], timeout: Duration) -> Self {
        Self {
            tokens: tokens.iter().map(|token| (*token).clone()).collect(),
            deadline: Instant::now().checked_add(timeout),
        }
    }

    /// Only a deadline: for cleanup, which must run after a cancellation.
    pub(crate) fn timeout(timeout: Duration) -> Self {
        Self::new(&[], timeout)
    }

    /// The same cancellation with a deadline at most `timeout` away.
    pub(crate) fn within(&self, timeout: Duration) -> Self {
        let deadline = Instant::now().checked_add(timeout);
        Self {
            tokens: self.tokens.clone(),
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
        if self.tokens.iter().any(Token::is_cancelled) {
            Err(Error::Cancelled)
        } else if self.remaining().is_zero() {
            Err(Error::TimedOut)
        } else {
            Ok(())
        }
    }

    /// Waits for a cancellation, whatever the deadline.
    pub(crate) async fn cancelled(&self) {
        match self.tokens.as_slice() {
            [] => std::future::pending().await,
            [one] => one.cancelled().await,
            [one, rest @ ..] => {
                // Two at most: the session's and the operation's.
                let other = async {
                    match rest.first() {
                        Some(token) => token.cancelled().await,
                        None => std::future::pending().await,
                    }
                };
                futures_lite::future::race(one.cancelled(), other).await;
            }
        }
    }

    async fn ended(&self) -> Error {
        let cancelled = async {
            self.cancelled().await;
            Error::Cancelled
        };
        let timed_out = async {
            match self.deadline {
                Some(deadline) => async_io::Timer::at(deadline).await,
                None => std::future::pending().await,
            };
            Error::TimedOut
        };
        futures_lite::future::or(cancelled, timed_out).await
    }

    /// Runs `future` unless the operation must end first.
    pub(crate) async fn run<T>(&self, future: impl Future<Output = T>) -> Result<T, Error> {
        self.check()?;
        futures_lite::future::or(async { Ok(future.await) }, async {
            Err(self.ended().await)
        })
        .await
    }

    pub(crate) async fn sleep(&self, duration: Duration) -> Result<(), Error> {
        self.run(async_io::Timer::after(duration)).await.map(drop)
    }
}
