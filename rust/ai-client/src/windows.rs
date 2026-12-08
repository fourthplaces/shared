//! One shut window per vendor, so a bad Jev key cannot stop writing, a bad OpenRouter key cannot stop deciding, and a
//! bad AssemblyAI key cannot stop either.
//! It fires only on account-wide failures (a bad key or no credit). A missing model, 5xx or timeout closes
//! no vendor-wide window. The 300 s is rev 15's `halt_window_s`; no incident is cited for the number.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use clock::{Clock, Stopwatch};

const SHUT_FOR: Duration = Duration::from_secs(300);

/// A stopwatch and never a wall time: the window is a duration, and a machine that steps its clock must not
/// open or close it.
pub(crate) struct Window {
    opened: Mutex<Option<Stopwatch>>,
}

impl Window {
    fn new() -> Window {
        Window { opened: Mutex::new(None) }
    }

    pub(crate) fn shut(&self, clock: &Clock) {
        *self.opened.lock().unwrap_or_else(PoisonError::into_inner) = Some(clock.stopwatch());
    }

    pub(crate) fn is_shut(&self) -> bool {
        match &*self.opened.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(watch) => watch.elapsed() < SHUT_FOR,
            None => false,
        }
    }
}

pub(crate) struct Windows {
    pub(crate) openrouter: Window,
    pub(crate) typesafe: Window,
    pub(crate) assemblyai: Window,
}

impl Windows {
    pub(crate) fn new() -> Windows {
        Windows { openrouter: Window::new(), typesafe: Window::new(), assemblyai: Window::new() }
    }
}
