//! Purpose: run the nine money contract scenarios on `PgLedger` and panic unless each one actually ran and passed on
//! Postgres (none skipped), and unless settling opened the `budget.settle` span.
//!
//! `budget.settle` is the one span name kept as an observation: `modules/dev/bench/spans.json` lists it in `watch`
//! and `modules/dev/bench/inflight.py` reads every span name from that file, so renaming the span would leave that
//! row at count 0. The other wallet span names have no reader in the tree and are not checked here.
//!
//! Requires a Postgres named by `TEST_DATABASE_URL` (CI: 127.0.0.1:55700).
//!
//! `TEST_DATABASE_URL=postgres://postgres@127.0.0.1:55700/postgres cargo run --locked -p budget --example money_scenarios_on_postgres`
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::disallowed_methods,
    reason = "tests, examples and experiments assert by panicking; they are not product code"
)]

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;

use budget::contract::{pg_fixture, run_one};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

/// Written out literally: the proof is that this exact string is opened, because a tool reads it by name.
const SETTLE_SPAN: &str = "budget.settle";

/// The money scenarios, taken from the contract's own table. Each must run and pass, never be skipped.
const CHECKS: [&str; 9] = [
    "C07", "C16", "C24", "C83", "C87", "C88", "C89", "C90", "C91",
];

/// Records whether budget opened the settlement span; no other name, field, parent or event is kept.
struct Opened {
    settled: Arc<AtomicBool>,
    next_id: AtomicU64,
}

impl Subscriber for Opened {
    fn enabled(&self, meta: &Metadata<'_>) -> bool {
        // The target is the emitting module, so a span another crate happens to name `budget.*` is not counted.
        meta.is_span() && (meta.target() == "budget" || meta.target().starts_with("budget::"))
    }
    fn new_span(&self, attributes: &Attributes<'_>) -> Id {
        if attributes.metadata().name() == SETTLE_SPAN {
            self.settled.store(true, Ordering::Relaxed);
        }
        Id::from_u64(1 + self.next_id.fetch_add(1, Ordering::Relaxed))
    }
    fn record(&self, _: &Id, _: &Record<'_>) {}
    fn record_follows_from(&self, _: &Id, _: &Id) {}
    fn event(&self, _: &Event<'_>) {}
    fn enter(&self, _: &Id) {}
    fn exit(&self, _: &Id) {}
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let url = std::env::var("TEST_DATABASE_URL")
        .expect("TEST_DATABASE_URL names a Postgres server this proof may create databases on");

    let settled = Arc::new(AtomicBool::new(false));
    tracing::subscriber::set_global_default(Opened {
        settled: settled.clone(),
        next_id: AtomicU64::new(0),
    })
    .expect("no other subscriber is installed in this process");

    for id in CHECKS {
        let report = run_one(id, || pg_fixture(&url)).await;
        assert_eq!(
            report.passed,
            [id],
            "{id} must run and pass on Postgres, not be skipped: {:?}",
            report.skipped
        );
    }

    assert!(
        settled.load(Ordering::Relaxed),
        "{SETTLE_SPAN} was never opened by {CHECKS:?}; modules/dev/bench/spans.json watches it by name"
    );
    println!(
        "money scenarios: ok ({} checks ran and passed on Postgres, {SETTLE_SPAN} opened)",
        CHECKS.len()
    );
}
