//! One source of time. The app makes a `Clock` once and hands it down; a test hands every crate a pretend
//! one that moves only when told to. Design: `docs/plans/v2/design/2026-10-06-clock.md` (frozen, rev 7).
//!
//! The clock only reads. Waiting is tokio's: the clock decides how long, `tokio::time::sleep` waits.

mod clock;
mod read;
mod stopwatch;

pub use clock::Clock;
#[cfg(feature = "testkit")]
pub use clock::ClockControl;
pub use stopwatch::Stopwatch;

/// The founder-approved name for "a point in time" (naming.md:71). It IS chrono's UTC time, so budget,
/// jotpad and archive (which say `DateTime<Utc>`) need no conversion.
pub type Time = chrono::DateTime<chrono::Utc>;

/// A calendar day with no time zone ("2026-10-10"): what a page or a person states as a day, and what "this
/// week" is counted from. Not an instant.
pub type Date = chrono::NaiveDate;

/// A date and a time of day as a page wrote them, with no zone ("2026-10-10 10:00"). "Saturday 10am" has no
/// date, so it stays words. Not an instant: nothing turns it into one by guessing a zone.
pub type LocalTime = chrono::NaiveDateTime;
