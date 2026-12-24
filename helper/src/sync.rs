//! Locking without poisoning. The app never sees a poisoned lock: a panic
//! ends the process (`panic = "abort"`). Tests unwind, and one failing while
//! holding a lock must not fail the others.
use std::sync::{Mutex, MutexGuard, PoisonError};

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
