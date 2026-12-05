//! The only file in the workspace that reads the machine's time. `clippy.toml` bans these calls everywhere
//! else, so a crate that wants the time has to hold a `Clock`, which ends up here.

use crate::Time;
use chrono::{TimeDelta, Timelike, Utc};
use std::time::Duration;

/// Postgres keeps microseconds and archive's replay compare needs a value to equal its read-back, so every
/// wall value is cut here, once, at the source. Subtracting (rather than `with_nanosecond`) keeps a
/// leap-second reading valid.
pub(crate) fn cut_to_micros(t: Time) -> Time {
    t - TimeDelta::nanoseconds(i64::from(t.nanosecond() % 1_000))
}

#[allow(clippy::disallowed_methods, reason = "the one place the wall clock is read (design 2026-10-06-clock.md section 4)")]
pub(crate) fn wall() -> Time {
    cut_to_micros(Utc::now())
}

#[allow(clippy::disallowed_methods, reason = "the one place the monotonic clock is read (design 2026-10-06-clock.md section 4)")]
pub(crate) fn instant() -> std::time::Instant {
    std::time::Instant::now()
}

#[allow(clippy::disallowed_methods, reason = "elapsed() reads the monotonic clock; only Stopwatch reaches it (design 2026-10-06-clock.md section 4)")]
pub(crate) fn since(began: std::time::Instant) -> Duration {
    began.elapsed()
}

#[cfg(feature = "testkit")]
#[allow(clippy::disallowed_methods, reason = "the one place the tokio clock is read, for the paused kind (design 2026-10-06-clock.md section 4)")]
pub(crate) fn tokio_instant() -> tokio::time::Instant {
    tokio::time::Instant::now()
}

/// `start + by`, cut to microseconds. Saturates at the last representable time instead of panicking: the
/// only way to get there is an `advance` of centuries, and a clock that panics inside a test helper would
/// hide the test's own failure.
#[cfg(feature = "testkit")]
pub(crate) fn after(start: Time, by: Duration) -> Time {
    let sum = match TimeDelta::from_std(by) {
        Ok(delta) => start.checked_add_signed(delta),
        Err(_) => None,
    };
    match sum {
        Some(t) => cut_to_micros(t),
        None => Time::MAX_UTC,
    }
}
