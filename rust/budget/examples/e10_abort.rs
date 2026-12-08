//! E10: abort the task of a paid call at every point (during the reserve, between the reserve
//! and the settle, at runtime shutdown), N times each, on a real Postgres. No reservation may be
//! left open and no Stated row may exist that no caller named.
//!
//! `TEST_DATABASE_URL=postgres://user@host:port/postgres cargo run -p budget --example e10_abort -- 100`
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

use std::sync::{Arc, Mutex};
use std::time::Duration;

use budget::contract::{noon, PgScratch};
use budget::ledger::{AmbientPayer, AnyPayer, CancelCheck, DayCap, LedgerPolicy, Setup};
use budget::pg::{PgLedger, PgPool};
use budget::{CallCost, FailCost, Metered, MeteredErr, Price, Repeatable, Usd};

#[derive(Debug)]
struct Reply;
impl Metered for Reply {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        CallCost::stated(Usd::from_micro_usd(700).unwrap())
    }
}
#[derive(Debug)]
struct Wire;
impl MeteredErr for Wire {
    fn cost(&self) -> FailCost {
        FailCost::unknown()
    }
}

#[derive(Clone, Copy)]
enum At {
    /// the runtime is dropped almost at once: the reserve is in flight
    Reserve,
    /// dropped while the provider call is parked
    MidCall,
    /// dropped right after the call returned: before the settle
    Settle,
}

#[tokio::main]
async fn main() {
    let n: usize = std::env::args()
        .nth(1)
        .and_then(|a| a.parse().ok())
        .unwrap_or(100);
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let scratch = PgScratch::create(&url).await;
    let pool: PgPool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(24)
        .connect(&scratch.url())
        .await
        .unwrap();
    budget::pg::migrate(&pool).await.unwrap();
    let payer = AmbientPayer::named("e10");
    let ledger = PgLedger::open(
        pool.clone(),
        Setup {
            policy: LedgerPolicy {
                settle_concurrency: nz(4),
                reserve_lock_timeout_ms: nz(2_000),
                settle_lock_timeout_ms: nz(5_000),
                seal_wait_ms: nz(1_000),
                retry_initial_ms: nz(2),
                retry_max_ms: nz(50),
                room_overshoot_micro_usd: nz(1_000_000),
            },
            clock: noon().clock(),
            payers: &[(AnyPayer::Ambient(payer), DayCap::Unmetered)],
        },
    )
    .await
    .unwrap();
    let named: Arc<Mutex<Vec<uuid::Uuid>>> = Arc::default();
    for at in [At::Reserve, At::MidCall, At::Settle] {
        for i in 0..n {
            // The runtime built below is killed: it must not be the one that opens a pool socket.
            budget::contract::warm_pool(&pool).await;
            let spend = ledger.ambient(payer, CancelCheck::never());
            let named = named.clone();
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                rt.block_on(async move {
                    let price = Price::new(Usd::from_micro_usd(1_000).unwrap()).unwrap();
                    tokio::spawn(async move {
                        let r = spend
                            .pay(price, move || async move {
                                if matches!(at, At::MidCall) {
                                    tokio::time::sleep(Duration::from_secs(3_600)).await;
                                }
                                Ok::<_, Wire>(Reply)
                            })
                            .await;
                        if let Ok(b) = r {
                            named.lock().unwrap().push(b.paid_ref.uuid());
                        }
                    });
                    // stagger the shutdown so it lands at different points of the reserve / call / settle
                    let wait = match at {
                        At::Reserve => Duration::from_micros((i as u64 * 37) % 1_500),
                        At::MidCall => Duration::from_millis(40),
                        At::Settle => Duration::from_micros(1_000 + (i as u64 * 53) % 4_000),
                    };
                    tokio::time::sleep(wait).await;
                });
                let _ = tx.send(());
            });
            let _ = rx.await;
        }
    }
    ledger
        .flush(Duration::from_secs(60))
        .await
        .expect("the outbox drains");
    let (open,): (i64,) =
        sqlx::query_as("SELECT count(*) FROM budget.reservation WHERE charge IS NULL")
            .fetch_one(&pool)
            .await
            .unwrap();
    let stated: Vec<(uuid::Uuid,)> =
        sqlx::query_as("SELECT id FROM budget.reservation WHERE charge = 'stated'")
            .fetch_all(&pool)
            .await
            .unwrap();
    let named: Vec<uuid::Uuid> = named.lock().unwrap().clone();
    let unnamed = stated.iter().filter(|(id,)| !named.contains(id)).count();
    let (rows, counted, sum): (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM budget.reservation),
                (SELECT coalesce(sum(spent_micro_usd),0)::bigint FROM budget.payer_day),
                (SELECT coalesce(sum(counted_micro_usd),0)::bigint FROM budget.reservation_charge)",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(
        counted, sum,
        "the counters equal the sum of the rows after {rows} aborted calls"
    );
    println!("open_after_abort={open} unnamed_measured={unnamed}");
    pool.close().await;
    scratch.drop_db().await;
    if open != 0 || unnamed != 0 {
        std::process::exit(1);
    }
}

fn nz(n: u32) -> std::num::NonZeroU32 {
    std::num::NonZeroU32::new(n).unwrap()
}
