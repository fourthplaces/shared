//! P01 / P02: the wait sampler. 256 reserve+settle pairs at 1, 8, 16, 32 and 64 in flight on a
//! real Postgres; every 10 ms a sampler reads `pg_stat_activity` (what the active budget statements
//! are waiting on) and the pool (is every connection checked out); prints
//! `ReserveWaits{lock, pool, io, cpu}` as the share of samples, and the p50/p99 of one pair.
//!
//! `#[ignore]`d: it measures, it does not assert a threshold (budget invents no thresholds; the
//! ratchet is written from the first run by `xtask gate`).
//! `TEST_DATABASE_URL=postgres://user@host:port/postgres cargo test -p budget --test x7_contention_measure -- --ignored --nocapture`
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

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use budget::contract::{noon, PgScratch};
use budget::ledger::{AmbientPayer, AnyPayer, CancelCheck, DayCap, LedgerPolicy, Setup};
use budget::pg::{PgLedger, PgPool};
use budget::{CallCost, FailCost, Metered, MeteredErr, Price, Repeatable, Usd};

#[derive(Debug)]
struct Reply;
impl Metered for Reply {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        CallCost::stated(Usd::from_micro_usd(900).unwrap())
    }
}
#[derive(Debug)]
struct Wire;
impl MeteredErr for Wire {
    fn cost(&self) -> FailCost {
        FailCost::unknown()
    }
}

#[derive(Default, Debug)]
struct Waits {
    samples: u64,
    lock: u64,
    pool: u64,
    io: u64,
    cpu: u64,
}

async fn sample(pool: PgPool, probe: PgPool, stop: Arc<AtomicBool>) -> Waits {
    let mut w = Waits::default();
    while !stop.load(Ordering::SeqCst) {
        tokio::time::sleep(Duration::from_millis(10)).await;
        let rows: Vec<(Option<String>, i64)> = sqlx::query_as(
            "SELECT wait_event_type, count(*) FROM pg_stat_activity
              WHERE datname = current_database() AND state = 'active' AND pid <> pg_backend_pid()
                AND query LIKE 'SELECT * FROM budget.%' GROUP BY 1",
        )
        .fetch_all(&probe)
        .await
        .unwrap_or_default();
        w.samples += 1;
        for (kind, n) in rows {
            match kind.as_deref() {
                Some("Lock") => w.lock += n as u64,
                Some("IO") | Some("BufferPin") => w.io += n as u64,
                None => w.cpu += n as u64,
                _ => {}
            }
        }
        if pool.num_idle() == 0 && pool.size() == pool.options().get_max_connections() {
            w.pool += 1;
        }
    }
    w
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "measures; needs TEST_DATABASE_URL"]
async fn reserve_waits() {
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let scratch = PgScratch::create(&url).await;
    let pool: PgPool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(40)
        .connect(&scratch.url())
        .await
        .unwrap();
    let probe: PgPool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(2)
        .connect(&scratch.url())
        .await
        .unwrap();
    budget::pg::migrate(&pool).await.unwrap();
    let payer = AmbientPayer::named("x7");
    let ledger = PgLedger::open(
        pool.clone(),
        Setup {
            policy: LedgerPolicy {
                settle_concurrency: nz(16),
                reserve_lock_timeout_ms: nz(5_000),
                settle_lock_timeout_ms: nz(10_000),
                seal_wait_ms: nz(1_000),
                retry_initial_ms: nz(5),
                retry_max_ms: nz(100),
                room_overshoot_micro_usd: nz(1_000_000),
            },
            clock: noon().clock(),
            payers: &[(AnyPayer::Ambient(payer), DayCap::Unmetered)],
        },
    )
    .await
    .unwrap();
    let price = Price::new(Usd::from_micro_usd(1_000).unwrap()).unwrap();
    println!(
        "shape: one hot payer-day row (every call is ambient); 256 reserve+settle pairs per level"
    );
    for in_flight in [1usize, 8, 16, 32, 64] {
        let stop = Arc::new(AtomicBool::new(false));
        let sampler = tokio::spawn(sample(pool.clone(), probe.clone(), stop.clone()));
        let sem = Arc::new(tokio::sync::Semaphore::new(in_flight));
        let started = Instant::now();
        let mut jobs = Vec::new();
        for _ in 0..256 {
            let permit = sem.clone().acquire_owned().await.unwrap();
            let spend = ledger.ambient(payer, CancelCheck::never());
            jobs.push(tokio::spawn(async move {
                let t = Instant::now();
                spend
                    .pay(price, || async { Ok::<_, Wire>(Reply) })
                    .await
                    .unwrap();
                drop(permit);
                t.elapsed()
            }));
        }
        let mut lat: Vec<Duration> = Vec::new();
        for j in jobs {
            lat.push(j.await.unwrap());
        }
        let wall = started.elapsed();
        ledger.flush(Duration::from_secs(30)).await.unwrap();
        stop.store(true, Ordering::SeqCst);
        let w = sampler.await.unwrap();
        lat.sort();
        let p = |q: f64| lat[((lat.len() as f64 * q) as usize).min(lat.len() - 1)];
        let share = |n: u64| {
            if w.samples == 0 {
                0.0
            } else {
                n as f64 / w.samples as f64
            }
        };
        println!(
            "in_flight={in_flight:<3} wall={wall:>8.1?} p50={:>8.1?} p99={:>8.1?} ReserveWaits{{lock: {:.2}, pool: {:.2}, io: {:.2}, cpu: {:.2}}} per sample ({} samples)",
            p(0.5),
            p(0.99),
            share(w.lock),
            share(w.pool),
            share(w.io),
            share(w.cpu),
            w.samples
        );
    }
    let (counted, rows): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT coalesce(sum(spent_micro_usd),0)::bigint FROM budget.payer_day)
              + (SELECT coalesce(sum(spent_micro_usd),0)::bigint FROM budget.payer_day_shard),
                (SELECT coalesce(sum(counted_micro_usd),0)::bigint FROM budget.reservation_charge)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        counted, rows,
        "the sampler's load left the counters equal to the rows"
    );
    pool.close().await;
    probe.close().await;
    scratch.drop_db().await;
}

fn nz(n: u32) -> std::num::NonZeroU32 {
    std::num::NonZeroU32::new(n).unwrap()
}
