use crate::{clock::Kind, read};
#[cfg(feature = "testkit")]
use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};
use std::time::Duration;
#[cfg(feature = "testkit")]
use tokio::runtime::Handle;

/// Cannot be read against another clock. Does not go backwards. On `real()` it does NOT count time the
/// machine slept, while `now()` does: macOS `std::time::Instant` is CLOCK_UPTIME_RAW, and on Linux it is CLOCK_MONOTONIC, which
/// also stops while the system is suspended (CLOCK_BOOTTIME is the Linux clock that keeps counting; this crate does not use it).
/// It moves with the clock it came from: with `ClockControl::advance` on `manual`, with tokio's paused time
/// on `tokio_paused`, with real time on `flowing` and `real()`.
#[derive(Clone, Debug)]
pub struct Stopwatch {
    began: Began,
}

#[derive(Clone, Debug)]
enum Began {
    /// `real()` and `flowing`: both move with the machine.
    Machine(std::time::Instant),
    #[cfg(feature = "testkit")]
    Manual { moved: Arc<AtomicU64>, at: u64 },
    #[cfg(feature = "testkit")]
    Tokio { rt: Handle, at: tokio::time::Instant },
}

impl Stopwatch {
    pub(crate) fn start(kind: &Kind) -> Stopwatch {
        let began = match kind {
            Kind::Real => Began::Machine(read::instant()),
            #[cfg(feature = "testkit")]
            Kind::Flowing { .. } => Began::Machine(read::instant()),
            #[cfg(feature = "testkit")]
            Kind::Manual { moved, .. } => Began::Manual {
                moved: Arc::clone(moved),
                at: moved.load(Ordering::Acquire),
            },
            #[cfg(feature = "testkit")]
            Kind::TokioPaused { rt, .. } => {
                let _inside = rt.enter();
                Began::Tokio {
                    rt: rt.clone(),
                    at: read::tokio_instant(),
                }
            }
        };
        Stopwatch { began }
    }

    pub fn elapsed(&self) -> Duration {
        match &self.began {
            Began::Machine(at) => read::since(*at),
            #[cfg(feature = "testkit")]
            Began::Manual { moved, at } => {
                Duration::from_nanos(moved.load(Ordering::Acquire).saturating_sub(*at))
            }
            #[cfg(feature = "testkit")]
            Began::Tokio { rt, at } => {
                let _inside = rt.enter();
                read::tokio_instant().saturating_duration_since(*at)
            }
        }
    }
}
