use crate::{read, Stopwatch, Time};
#[cfg(feature = "testkit")]
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
#[cfg(feature = "testkit")]
use std::time::Duration;
#[cfg(feature = "testkit")]
use tokio::runtime::Handle;

/// One source of time. Clone freely; every clone reads the same time.
///
/// A struct and not a trait, on purpose: a trait lets any crate write its own clock, which is the problem
/// this crate exists to remove. No `Default` (no accidental clock), no way to write a third kind.
#[derive(Clone, Debug)]
pub struct Clock {
    kind: Kind,
}

#[derive(Clone, Debug)]
pub(crate) enum Kind {
    Real,
    #[cfg(feature = "testkit")]
    Manual {
        start: Time,
        moved: Arc<AtomicU64>,
    },
    #[cfg(feature = "testkit")]
    Flowing {
        start: Time,
        began: std::time::Instant,
    },
    /// Tokio's clock belongs to a runtime, not the process (`with_clock` asks `Handle::try_current`), so the
    /// handle is kept and every read happens inside it. Budget settles on its own thread with its own
    /// unpaused runtime; a plain `tokio::time::Instant::now()` there would read real time while the caller
    /// reads paused time.
    #[cfg(feature = "testkit")]
    TokioPaused {
        rt: Handle,
        start: Time,
        began: tokio::time::Instant,
    },
}

impl Clock {
    /// The only reader of the OS clock. Only production's `main` names it.
    pub fn real() -> Clock {
        Clock { kind: Kind::Real }
    }

    /// Stands still until the returned `ClockControl` moves it. For tests with real Postgres or no runtime.
    #[cfg(feature = "testkit")]
    pub fn manual(start: Time) -> (Clock, ClockControl) {
        let moved = Arc::new(AtomicU64::new(0));
        let clock = Clock {
            kind: Kind::Manual {
                start: read::cut_to_micros(start),
                moved: Arc::clone(&moved),
            },
        };
        (clock, ClockControl { moved })
    }

    /// Real flow from `start`; nothing moves it. The virtual world picks a `start` per run.
    #[cfg(feature = "testkit")]
    pub fn flowing(start: Time) -> Clock {
        Clock {
            kind: Kind::Flowing {
                start: read::cut_to_micros(start),
                began: read::instant(),
            },
        }
    }

    /// Follows tokio's paused time of the runtime it is built in. Panics outside a runtime.
    /// Build it inside a `start_paused` test.
    #[cfg(feature = "testkit")]
    pub fn tokio_paused(start: Time) -> Clock {
        let rt = Handle::current();
        let began = {
            let _inside = rt.enter();
            read::tokio_instant()
        };
        Clock {
            kind: Kind::TokioPaused {
                rt,
                start: read::cut_to_micros(start),
                began,
            },
        }
    }

    /// Whole microseconds, UTC. Can step backwards on `real()` if the machine is corrected:
    /// never subtract two of these to get a duration.
    pub fn now(&self) -> Time {
        match &self.kind {
            Kind::Real => read::wall(),
            #[cfg(feature = "testkit")]
            Kind::Manual { start, moved } => {
                read::after(*start, Duration::from_nanos(moved.load(Ordering::Acquire)))
            }
            #[cfg(feature = "testkit")]
            Kind::Flowing { start, began } => read::after(*start, read::since(*began)),
            #[cfg(feature = "testkit")]
            Kind::TokioPaused { rt, start, began } => {
                let _inside = rt.enter();
                read::after(
                    *start,
                    read::tokio_instant().saturating_duration_since(*began),
                )
            }
        }
    }

    pub fn stopwatch(&self) -> Stopwatch {
        Stopwatch::start(&self.kind)
    }
}

/// The only way to move a `manual` clock. A crate holding a `Clock` cannot move it.
#[cfg(feature = "testkit")]
#[derive(Clone, Debug)]
pub struct ClockControl {
    moved: Arc<AtomicU64>,
}

#[cfg(feature = "testkit")]
impl ClockControl {
    /// Forward only. Wakes nobody: a sleeper on a tokio timer needs `tokio_paused` and `tokio::time::advance`.
    /// Nanoseconds in a `u64` last about 584 years, far past any test.
    pub fn advance(&self, by: Duration) {
        let nanos = u64::try_from(by.as_nanos()).unwrap_or(u64::MAX);
        self.moved.fetch_add(nanos, Ordering::AcqRel);
    }
}
