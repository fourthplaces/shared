//! Runs the contract suite on the fake and, when `TEST_DATABASE_URL` is set, on a scratch
//! database of that server: prints `fake: ok` and `pg: ok`. A ledger that was not run is never
//! reported as passing.
//!
//! `TEST_DATABASE_URL=postgres://user@host:port/postgres cargo run -p budget --example contract`
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::disallowed_methods,
    clippy::cast_possible_truncation,
    clippy::let_underscore_must_use,
    clippy::map_err_ignore,
    clippy::fn_params_excessive_bools,
    reason = "tests, examples and experiments assert and time by panicking and by the wall clock; they are not product code"
)]

use budget::contract::{self, fake_fixture, pg_fixture};

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let r = contract::run(fake_fixture).await;
    for (id, why) in &r.skipped {
        println!("skipped on the fake: {id}: {why}");
    }
    println!(
        "fake: ok ({} checks, {} skipped with a reason)",
        r.passed.len(),
        r.skipped.len()
    );
    match std::env::var("TEST_DATABASE_URL") {
        Ok(url) => {
            let r = contract::run(|| pg_fixture(&url)).await;
            println!("pg: ok ({} checks)", r.passed.len());
        }
        Err(_) => {
            println!("pg: NOT RUN (TEST_DATABASE_URL is not set)");
            std::process::exit(2);
        }
    }
}
