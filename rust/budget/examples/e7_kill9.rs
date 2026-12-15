//! E7: `kill -9` between the reserve and the provider's response, on a real Postgres, in a real
//! child process: 5 times with a takeover (the app's sweep) between, at n = 1, 4, 16 calls in
//! flight; then a keyed call killed after its paid call and retried with no supervisor.
//!
//! The provider is a table the child writes to from INSIDE the paid closure, which budget only
//! invokes after admission: a provider charge with no ledger row is the cap bypass this proves
//! cannot happen. After the kill the holds stay counted at their bound (Rule U), so the cap holds
//! with no sweep; the sweep only turns `InFlight` into `Unknown` so a keyed retry stops reading
//! "ask later".
//!
//! `TEST_DATABASE_URL=postgres://user@host:port/postgres cargo run -p budget --example e7_kill9`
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

use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::Duration;

use budget::contract::PgScratch;
use budget::ledger::{
    Abandon, AmbientPayer, AnyPayer, CancelCheck, Clock, DayCap, LedgerPolicy, Setup, Sweeps,
};
use budget::pg::{PgLedger, PgPool};
use budget::{
    CallCost, Effect, FailCost, Metered, MeteredErr, Once, Price, Prior, ReservationId, Undecided,
    Usd,
};

const PRICE_MICRO: u64 = 4_000;

#[derive(Debug)]
struct Delivered;
impl Metered for Delivered {
    type Kind = Effect;
    fn cost(&self) -> CallCost {
        CallCost::stated(Usd::from_micro_usd(PRICE_MICRO).unwrap())
    }
}
#[derive(Debug)]
struct Wire;
impl MeteredErr for Wire {
    fn cost(&self) -> FailCost {
        FailCost::unknown()
    }
}

fn policy() -> LedgerPolicy {
    LedgerPolicy {
        settle_concurrency: nz(4),
        reserve_lock_timeout_ms: nz(2_000),
        settle_lock_timeout_ms: nz(5_000),
        seal_wait_ms: nz(1_000),
        retry_initial_ms: nz(5),
        retry_max_ms: nz(50),
        room_overshoot_micro_usd: nz(1_000_000),
    }
}

fn price() -> Price {
    Price::new(Usd::from_micro_usd(PRICE_MICRO).unwrap()).unwrap()
}

async fn open(pool: PgPool) -> std::sync::Arc<PgLedger> {
    PgLedger::open(
        pool,
        Setup {
            policy: policy(),
            clock: Clock::from_fn(chrono::Utc::now),
            payers: &[(AnyPayer::Ambient(AmbientPayer::named("e7")), DayCap::Unmetered)],
        },
    )
    .await
    .unwrap()
}

#[tokio::main]
async fn main() {
    let args: Vec<String> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("child") => return child(&args[2], &args[3]).await,
        Some("child-keyed") => return child_keyed(&args[2], &args[3]).await,
        _ => {}
    }
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let scratch = PgScratch::create(&url).await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(12)
        .connect(&scratch.url())
        .await
        .unwrap();
    budget::pg::migrate(&pool).await.unwrap();
    sqlx::raw_sql("CREATE TABLE provider_charge (key uuid PRIMARY KEY)")
        .execute(&pool)
        .await
        .unwrap();
    let ledger = open(pool.clone()).await;
    let (mut charges_without_ledger_row, mut orphans_over_in_flight, mut in_flight_total) =
        (0i64, 0i64, 0i64);

    for n in [1usize, 4, 16] {
        for _round in 0..5 {
            let mut proc = Command::new(std::env::current_exe().unwrap())
                .args(["child", &scratch.url(), &n.to_string()])
                .stdout(Stdio::piped())
                .spawn()
                .expect("spawn the child");
            let mut lines = BufReader::new(proc.stdout.take().unwrap()).lines();
            let ready = lines.next().expect("the child says READY").unwrap();
            assert_eq!(ready, "READY");
            proc.kill().expect("kill -9");
            proc.wait().unwrap();

            // every provider charge has a ledger row under its key, written BEFORE the provider ran
            let (missing,): (i64,) = sqlx::query_as(
                "SELECT count(*) FROM provider_charge p WHERE NOT EXISTS (SELECT 1 FROM budget.reservation r WHERE r.id = p.key)",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            charges_without_ledger_row += missing;
            // the orphans are at most the calls that were in flight, and they stay counted
            in_flight_total += n as i64;
            let (orphans,): (i64,) = sqlx::query_as("SELECT count(*) FROM budget.reservation WHERE charge IS NULL OR charge = 'unknown'").fetch_one(&pool).await.unwrap();
            orphans_over_in_flight += (orphans - in_flight_total).max(0);
            let (held,): (i64,) = sqlx::query_as("SELECT coalesce(sum(held_micro_usd),0)::bigint FROM budget.reservation WHERE charge IS NULL").fetch_one(&pool).await.unwrap();
            let (counted,): (i64,) = sqlx::query_as(
                "SELECT (SELECT coalesce(sum(spent_micro_usd),0)::bigint FROM budget.payer_day)
                      + (SELECT coalesce(sum(spent_micro_usd),0)::bigint FROM budget.payer_day_shard)",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert!(
                counted >= held,
                "the cap holds with no sweep: killed holds stay counted at their bound"
            );

            // a takeover: the app's sweep closes the orphans Unknown; no counter moves
            tokio::time::sleep(Duration::from_millis(5)).await;
            let before = counted;
            let swept_before: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM budget.reservation WHERE charge = 'unknown'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            ledger
                .close_abandoned(
                    Abandon::Ambient,
                    Duration::from_millis(1),
                    nz(10_000),
                )
                .await
                .unwrap();
            let (after,): (i64,) = sqlx::query_as(
                "SELECT (SELECT coalesce(sum(spent_micro_usd),0)::bigint FROM budget.payer_day)
                      + (SELECT coalesce(sum(spent_micro_usd),0)::bigint FROM budget.payer_day_shard)",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(before, after, "an Unknown close never moves a counter");
            let swept_after: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM budget.reservation WHERE charge = 'unknown'",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(
                swept_after - swept_before,
                n as i64,
                "the sweep closed exactly the {n} killed holds"
            );
        }
    }

    // summarize: killed after its paid call, then retried with no supervisor
    let key = ReservationId::for_new_row();
    let mut proc = Command::new(std::env::current_exe().unwrap())
        .args(["child-keyed", &scratch.url(), &key.uuid().to_string()])
        .stdout(Stdio::piped())
        .spawn()
        .expect("spawn the keyed child");
    let mut lines = BufReader::new(proc.stdout.take().unwrap()).lines();
    assert_eq!(lines.next().unwrap().unwrap(), "READY");
    proc.kill().unwrap();
    proc.wait().unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let spend = ledger.ambient(AmbientPayer::named("e7"), CancelCheck::never());
    let retry = |ledger_spend: budget::Spend| async move {
        ledger_spend
            .pay_once(key, price(), || async {
                panic!("a retry must never reach the provider");
                #[allow(unreachable_code)]
                Ok::<Delivered, Wire>(Delivered)
            })
            .await
    };
    match retry(spend.clone()).await.unwrap() {
        Once::Skipped(u) => assert_eq!(
            u.prior,
            Prior::Undecided(Undecided::InFlight),
            "with no supervisor the killed call reads InFlight"
        ),
        Once::Sent(_) => panic!("the retry dispatched"),
    }
    ledger
        .close_abandoned(
            Abandon::Ambient,
            Duration::from_millis(1),
            nz(100),
        )
        .await
        .unwrap();
    match retry(spend).await.unwrap() {
        Once::Skipped(u) => assert!(
            matches!(u.prior, Prior::Undecided(Undecided::Unknown { .. })),
            "after the sweep it reads Unknown, never Billed: {:?}",
            u.prior
        ),
        Once::Sent(_) => panic!("the retry dispatched"),
    }
    let (charges,): (i64,) = sqlx::query_as("SELECT count(*) FROM provider_charge WHERE key = $1")
        .bind(key)
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        charges, 1,
        "the provider was charged exactly once for the keyed call"
    );

    println!("charges_without_ledger_row={charges_without_ledger_row} orphans_over_in_flight={orphans_over_in_flight}");
    pool.close().await;
    scratch.drop_db().await;
    if charges_without_ledger_row != 0 || orphans_over_in_flight != 0 {
        std::process::exit(1);
    }
}

/// n paid calls in flight, each a `pay_once` whose provider call records a charge and then never
/// returns; READY once all n have been charged by the provider.
async fn child(url: &str, n: &str) {
    let n: usize = n.parse().unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(24)
        .connect(url)
        .await
        .unwrap();
    let ledger = open(pool.clone()).await;
    let (base,): (i64,) = sqlx::query_as("SELECT count(*) FROM provider_charge")
        .fetch_one(&pool)
        .await
        .unwrap();
    for _ in 0..n {
        let spend = ledger.ambient(AmbientPayer::named("e7"), CancelCheck::never());
        let pool = pool.clone();
        tokio::spawn(async move {
            let key = ReservationId::for_new_row();
            let _ = spend
                .pay_once(key, price(), move || async move {
                    sqlx::query("INSERT INTO provider_charge (key) VALUES ($1)")
                        .bind(key.uuid())
                        .execute(&pool)
                        .await
                        .unwrap();
                    std::future::pending::<()>().await;
                    Ok::<Delivered, Wire>(Delivered)
                })
                .await;
        });
    }
    loop {
        let (k,): (i64,) = sqlx::query_as("SELECT count(*) FROM provider_charge")
            .fetch_one(&pool)
            .await
            .unwrap();
        let (charged,): (i64,) =
            sqlx::query_as("SELECT count(*) FROM budget.reservation WHERE charge IS NULL")
                .fetch_one(&pool)
                .await
                .unwrap();
        if charged >= n as i64 && k - base >= n as i64 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    println!("READY");
    std::future::pending::<()>().await;
}

/// One keyed call whose provider call records a charge under its key and never returns.
async fn child_keyed(url: &str, key: &str) {
    let key = ReservationId::from_uuid(key.parse().unwrap()).unwrap();
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(8)
        .connect(url)
        .await
        .unwrap();
    let ledger = open(pool.clone()).await;
    let spend = ledger.ambient(AmbientPayer::named("e7"), CancelCheck::never());
    let provider = pool.clone();
    tokio::spawn(async move {
        let _ = spend
            .pay_once(key, price(), move || async move {
                sqlx::query("INSERT INTO provider_charge (key) VALUES ($1)")
                    .bind(key.uuid())
                    .execute(&provider)
                    .await
                    .unwrap();
                std::future::pending::<()>().await;
                Ok::<Delivered, Wire>(Delivered)
            })
            .await;
    });
    loop {
        let (k,): (i64,) = sqlx::query_as("SELECT count(*) FROM provider_charge WHERE key = $1")
            .bind(key.uuid())
            .fetch_one(&pool)
            .await
            .unwrap();
        if k == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    println!("READY");
    std::future::pending::<()>().await;
}

fn nz(n: u32) -> std::num::NonZeroU32 {
    std::num::NonZeroU32::new(n).unwrap()
}
