//! What a check remembers inside one process: how many Jev requests a `.measuring` run has made, whether an
//! account problem has latched it off Jev, and which stale records have already been reported.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};

#[derive(Default)]
struct Seen {
    calls: u32,
    latched: bool,
}

#[derive(Default)]
struct Book {
    by_check: HashMap<String, Seen>,
    stale_reported: HashSet<String>,
}

/// Keyed by the check's digest, so an edited check starts a fresh count. A restart resets everything, which is the
/// retry for a latch and why `.measuring` also carries a date as its outer bound.
#[derive(Default)]
pub(crate) struct Counters {
    book: Mutex<Book>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Claim {
    /// One call counted; the request may go.
    Granted,
    /// `max_calls` already spent.
    Spent,
    /// An account problem latched this check off Jev earlier in this process.
    Latched,
}

impl Counters {
    fn book(&self) -> std::sync::MutexGuard<'_, Book> {
        // A poisoned lock only means another call panicked; its counts are still the best record there is.
        self.book.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Latched is checked before the count, so a latched check spends no more of its calls. One lock, so two
    /// racing calls cannot both take the last one.
    pub(crate) fn claim(&self, digest: &str, max_calls: u32) -> Claim {
        let mut book = self.book();
        let seen = book.by_check.entry(digest.to_owned()).or_default();
        if seen.latched {
            Claim::Latched
        } else if seen.calls >= max_calls {
            Claim::Spent
        } else {
            seen.calls += 1;
            Claim::Granted
        }
    }

    /// Latches this check off Jev for the remainder of the process.
    /// Returns `true` only on the first call that transitions it from unlatched to latched.
    pub(crate) fn latch(&self, digest: &str) -> bool {
        let mut book = self.book();
        let seen = book.by_check.entry(digest.to_owned()).or_default();
        if seen.latched {
            false
        } else {
            seen.latched = true;
            true
        }
    }

    pub(crate) fn is_latched(&self, digest: &str) -> bool {
        self.book().by_check.get(digest).is_some_and(|seen| seen.latched)
    }

    /// True the first time this process sees this stale record, so the error is logged once, not per call.
    pub(crate) fn first_stale(&self, digest: &str) -> bool {
        self.book().stale_reported.insert(digest.to_owned())
    }
}
