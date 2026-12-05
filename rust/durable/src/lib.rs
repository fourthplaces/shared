//! Saved handler executions, local result journals, and their event descendants.
//! Effects outside the store must recover their original result when repeated.
extern crate self as durable;

mod context;
mod engine;
mod event;
mod failure;
mod handler;
mod journal;
mod memory;
mod pg;
mod store;

pub use context::{Ctx, Execution};
pub use durable_derive::handler;
pub use engine::{durable, Builder, Engine, PgRootSource};
pub use event::{Event, EventId, Key, Outcome, Receipt, Settled, Status};
pub use failure::{Error, Failure, FailureClass};
pub use memory::memory_store;
pub use pg::{migrate, pg_store};
pub use store::{Attempt, AttemptOutcome, HistoryPage, Store};

#[doc(hidden)]
pub mod __durable {
    pub use crate::handler::{Handler, Registration};
}
