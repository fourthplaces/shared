//! Attack on money caps under concurrency, on the real Postgres ledger (`#[ignore]`d: needs TEST_DATABASE_URL). Black-box: public API only.
//! The scenarios are `break_caps_fake.rs`'s own, included as `shared`; this file only supplies the ledger they run on.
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

#[path = "break_caps_fake.rs"]
mod shared;

use std::sync::Arc;
use std::time::Duration;

use budget::contract::PgScratch;
use budget::ledger::*;
use budget::pg::{PgLedger, PgPool};
use shared::*;

impl Rig for PgLedger {
    async fn drained(&self) {
        self.flush(Duration::from_secs(30)).await.unwrap();
    }
}

fn base_url() -> String {
    std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL names a Postgres server this suite may create databases on")
}

/// A scratch database per test, migrated, with a pool on it. The caller drops it with `drop_scratch`, also when the test body panics.
async fn scratch() -> (PgScratch, PgPool) {
    let db = PgScratch::create(&base_url()).await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(48)
        .acquire_timeout(Duration::from_secs(40))
        .connect(&db.url())
        .await
        .unwrap();
    budget::pg::migrate(&pool).await.unwrap_or_else(|e| panic!("{e}"));
    (db, pool)
}
async fn drop_scratch(db: PgScratch, pool: PgPool) {
    pool.close().await;
    db.drop_db().await;
}
fn policy() -> LedgerPolicy {
    LedgerPolicy {
        settle_concurrency: nz(8),
        reserve_lock_timeout_ms: nz(30_000),
        settle_lock_timeout_ms: nz(30_000),
        seal_wait_ms: nz(5_000),
        retry_initial_ms: nz(10),
        retry_max_ms: nz(250),
        room_overshoot_micro_usd: nz(1_000_000),
    }
}
async fn open_with(pool: &PgPool, payers: &[(AnyPayer, DayCap)]) -> Arc<PgLedger> {
    PgLedger::open(pool.clone(), Setup { policy: policy(), clock: Clock::from_fn(chrono::Utc::now), payers }).await.unwrap()
}

macro_rules! t {
    ($name:ident, |$l:ident| $body:expr) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
        #[ignore = "needs a Postgres server: TEST_DATABASE_URL"]
        async fn $name() {
            let (db, pool) = scratch().await;
            let $l = open_with(&pool, &[]).await;
            let res = tokio::time::timeout(Duration::from_secs(55), tokio::spawn($body)).await;
            drop_scratch(db, pool).await;
            match res.expect("test exceeded its time box") {
                Ok(()) => {}
                Err(e) => std::panic::resume_unwind(e.into_panic()),
            }
        }
    };
}

t!(saturate_64_stated, |l| s_saturate(l, 64, 0));
t!(saturate_200_stated, |l| s_saturate(l, 200, 0));
t!(saturate_64_half_stated, |l| s_saturate(l, 64, 1));
t!(saturate_200_free, |l| s_saturate(l, 200, 2));
t!(saturate_64_unknown, |l| s_saturate(l, 64, 3));
t!(triple_64_day_binds, |l| s_triple(l, 64, d(7)));
t!(triple_200_day_binds, |l| s_triple(l, 200, d(7)));
t!(triple_64_day_loose, |l| s_triple(l, 64, d(100)));
t!(day_cap_alone_64, |l| s_day_only(l, 64));
t!(nested_over_remaining_64, |l| s_nested_over_remaining(l, 64));
t!(nested_shapes, |l| s_nested_shapes(l));
t!(nested_all_levels_64, |l| s_nested_all_levels(l, 64));
t!(nested_all_levels_200, |l| s_nested_all_levels(l, 200));
t!(nested_siblings_64, |l| s_nested_siblings(l, 64, false));
t!(nested_siblings_laundered_outer_64, |l| s_nested_siblings(l, 64, true));
t!(leaked_sub_spend, |l| s_leaked_spend(l));
t!(attempts_parallel_64, |l| s_attempts_parallel(l, 64));
t!(attempts_parallel_200, |l| s_attempts_parallel(l, 200));
t!(same_work_key_race, |l| s_same_key_race(l));
t!(crash_loop, |l| s_crash_loop(l, 8));
t!(dropped_attempt_spend_is_cancelled, |l| s_dropped_spend_cancelled(l));
t!(unknown_holds_fill_allowance, |l| s_unknown_fills(l));
t!(grant_mid_flight, |l| s_grant(l, 64));
t!(overrun_sequential, |l| s_overrun_sequential(l));
t!(overrun_concurrent_64, |l| s_overrun_concurrent(l, 64));
t!(overrun_nested, |l| s_overrun_nested(l));
t!(repeat_saturate, |l| async move {
    for i in 0..6usize {
        s_saturate(l.clone(), 6 + (i * 29) % 90, (i % 4) as u8).await;
    }
});
t!(repeat_triple_and_nested, |l| async move {
    for i in 0..4usize {
        s_triple(l.clone(), 8 + (i * 23) % 80, d(7)).await;
        s_nested_all_levels(l.clone(), 6 + (i * 17) % 60).await;
        s_nested_siblings(l.clone(), 6 + (i * 17) % 60, i % 2 == 0).await;
    }
});
t!(repeat_attempts_and_grants, |l| async move {
    for i in 0..4usize {
        s_attempts_parallel(l.clone(), 6 + (i * 37) % 100).await;
        s_grant(l.clone(), 6 + (i * 19) % 60).await;
        s_overrun_concurrent(l.clone(), 6 + (i * 19) % 60).await;
    }
});

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs a Postgres server: TEST_DATABASE_URL"]
async fn ambient_day_cap_64() {
    let (db, pool) = scratch().await;
    let payer = AmbientPayer::named("break-caps-ambient");
    let l = open_with(&pool, &[(AnyPayer::Ambient(payer), DayCap::Limited(d(5)))]).await;
    let spend = l.ambient(payer, CancelCheck::never());
    let res = tokio::time::timeout(Duration::from_secs(55), tokio::spawn(s_ambient(l, spend, payer, 64))).await;
    drop_scratch(db, pool).await;
    match res.expect("test exceeded its time box") {
        Ok(()) => {}
        Err(e) => std::panic::resume_unwind(e.into_panic()),
    }
}

fn nz(n: u32) -> std::num::NonZeroU32 {
    std::num::NonZeroU32::new(n).unwrap()
}
