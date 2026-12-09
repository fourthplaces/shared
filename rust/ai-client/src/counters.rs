//! What a check remembers inside one process: how many Jev requests a `.measuring` run has made, whether an
//! account problem has latched it off Jev, and which stale records have already been reported.

use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use clock::{Clock, Stopwatch};

/// How long a `JevFirst` check cools down off Jev after a per-check 400/422 refusal before
/// probing Jev again (half-open). Matches `windows::SHUT_FOR` so one bad input cannot disable
/// Jev for the lifetime of the process.
const COOLDOWN_FOR: Duration = Duration::from_secs(300);

enum Cooldown {
    /// Active (or expired) cooldown started at `watch`.
    Cooling(Stopwatch),
    /// Cooldown expired and one caller is currently probing Jev; stores the expired stopwatch so
    /// an unsent/inconclusive probe (`OutOfMoney`, HTTP 413, `World`, cancellation) releases the
    /// probe slot without re-arming a fresh 300s cooldown.
    Probing(Stopwatch),
}

#[derive(Default)]
struct Seen {
    calls: u32,
    latched: bool,
    cooldown: Option<Cooldown>,
}

/// RAII guard for a `JevFirst` half-open probe. If dropped while the check is still `Probing`
/// (e.g. `OutOfMoney`, HTTP 413, transient `World` error, or task cancellation), restores the
/// previous expired stopwatch so the next eligible caller can probe immediately instead of
/// locking the check out for another `COOLDOWN_FOR`.
pub(crate) struct JevProbeGuard<'a> {
    counters: &'a Counters,
    digest: String,
}

impl Drop for JevProbeGuard<'_> {
    fn drop(&mut self) {
        let mut book = self.counters.book();
        if let Some(seen) = book.by_check.get_mut(&self.digest) {
            if matches!(seen.cooldown, Some(Cooldown::Probing(_))) {
                if let Some(Cooldown::Probing(expired)) = seen.cooldown.take() {
                    seen.cooldown = Some(Cooldown::Cooling(expired));
                }
            }
        }
    }
}

/// Outcome of checking the `JevFirst` half-open cooldown gate before calling Jev.
pub(crate) enum JevGate<'a> {
    /// Active cooldown or another caller is already probing: skip Jev.
    Skip,
    /// Proceed to call Jev. Holds a `JevProbeGuard` when this caller owns the half-open probe.
    Proceed(Option<JevProbeGuard<'a>>),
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

    /// Places a `JevFirst` check into a fresh bounded cooldown (`COOLDOWN_FOR`).
    /// Returns `true` when transitioning from active or half-open `Probing` into a new cooldown
    /// episode so callers log once per cooldown episode (including repeated probe failures).
    pub(crate) fn cool_down(&self, digest: &str, clock: &Clock) -> bool {
        let mut book = self.book();
        let seen = book.by_check.entry(digest.to_owned()).or_default();
        let already_cooling = matches!(
            &seen.cooldown,
            Some(Cooldown::Cooling(watch)) if watch.elapsed() < COOLDOWN_FOR
        );
        seen.cooldown = Some(Cooldown::Cooling(clock.stopwatch()));
        !already_cooling
    }

    /// Half-open gate for `JevFirst`:
    /// - Returns `JevGate::Skip` while `Cooling` is unexpired or another caller is `Probing`.
    /// - When `Cooling` has expired, transitions to `Probing` and returns a `JevProbeGuard` so
    ///   only one caller probes Jev; if the probe does not settle as success (`clear_cooldown`)
    ///   or per-check refusal (`cool_down`), dropping the guard restores the expired stopwatch.
    pub(crate) fn jev_gate(&self, digest: &str) -> JevGate<'_> {
        let mut book = self.book();
        let Some(seen) = book.by_check.get_mut(digest) else {
            return JevGate::Proceed(None);
        };
        match &seen.cooldown {
            Some(Cooldown::Cooling(watch)) if watch.elapsed() < COOLDOWN_FOR => JevGate::Skip,
            Some(Cooldown::Probing(_)) => JevGate::Skip,
            Some(Cooldown::Cooling(_)) => {
                if let Some(Cooldown::Cooling(expired)) = seen.cooldown.take() {
                    seen.cooldown = Some(Cooldown::Probing(expired));
                }
                JevGate::Proceed(Some(JevProbeGuard {
                    counters: self,
                    digest: digest.to_owned(),
                }))
            }
            None => JevGate::Proceed(None),
        }
    }

    /// Clears any active `JevFirst` cooldown or probe state after a successful Jev reply.
    pub(crate) fn clear_cooldown(&self, digest: &str) {
        if let Some(seen) = self.book().by_check.get_mut(digest) {
            seen.cooldown = None;
        }
    }

    /// True the first time this process sees this stale record, so the error is logged once, not per call.
    pub(crate) fn first_stale(&self, digest: &str) -> bool {
        self.book().stale_reported.insert(digest.to_owned())
    }
}
