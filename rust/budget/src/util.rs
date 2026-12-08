//! The one place a poisoned lock is read through: a panic in a test or in an organ's closure
//! must not turn every later ledger call into a second panic.

#[cfg(any(feature = "pg", feature = "fakes"))]
use std::sync::{Mutex, MutexGuard, PoisonError};

/// Locks `m`; a poisoned lock yields its data (budget's critical sections leave no half state:
/// each is one function call over plain values).
#[cfg(any(feature = "pg", feature = "fakes"))]
pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The answer to a `send` whose receiver may legitimately be gone (a caller that dropped its
/// future, a waiter that timed out): there is nobody to tell, and the ledger row already carries
/// the truth. Named so every such site says why it ignores the result.
#[cfg(any(feature = "pg", feature = "fakes"))]
pub(crate) fn sent_or_gone<T, E>(result: Result<T, E>) {
    match result {
        Ok(_) | Err(_) => {}
    }
}

/// A scripted `FailAfterCommit`: the op ran and committed, and its reply is lost on purpose.
#[cfg(feature = "fakes")]
pub(crate) fn lose_reply<T>(reply: T) {
    drop(reply);
}
