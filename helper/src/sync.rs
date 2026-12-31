//! Locking without poisoning. A panic stops the app (`crashlog::on_panic`),
//! and its shutdown still takes the locks a panicking task held: they only
//! stop things and close sessions, never trust the data to go on. Tests
//! unwind too, and one failing while holding a lock must not fail the
//! others.
use std::sync::{Mutex, MutexGuard, PoisonError};

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
