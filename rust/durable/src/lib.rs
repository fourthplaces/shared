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
#[cfg(feature = "pg")]
mod pg;
#[cfg(feature = "sqlite")]
mod sqlite;
mod store;

pub use context::{Ctx, Execution};
pub use durable_derive::handler;
#[cfg(feature = "pg")]
pub use engine::PgRootSource;
pub use engine::{durable, Builder, Engine};
pub use event::{Event, EventId, Key, Outcome, Receipt, Settled, Status};
pub use failure::{Error, Failure, FailureClass};
pub use memory::memory_store;
#[cfg(feature = "pg")]
pub use pg::{migrate, pg_store};
#[cfg(feature = "sqlite")]
pub use sqlite::{migrate_sqlite, sqlite_store, sqlite_store_from_connection};
pub use store::{Attempt, AttemptOutcome, HistoryPage, Store};

#[doc(hidden)]
pub mod __durable {
    pub use crate::handler::{Handler, Registration};
}
