//! PG16 verification for `0016_payer_day_shard.sql` and `SKIP LOCKED` in `close_abandoned`:
//! - `DayCap::Unmetered` spreads writes across `budget.payer_day_shard (0..31)` without creating a
//!   hot `budget.payer_day` row, preserving exact L2 conservation across `audit`, `admission`, and
//!   `today` (including ambient overruns and mid-flight voids).
//! - Switching an `Unmetered` payer to `DayCap::Limited` mid-day enforces the cap over the combined
//!   sharded + unsharded spend and keeps `audit` drift-free.
//! - `close_abandoned` with `SKIP LOCKED` skips a locked open reservation without blocking and
//!   closes unlocked siblings promptly.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use
)]

use std::num::NonZeroU32;
use std::time::{Duration, Instant};

use budget::contract::{noon, PgScratch};
use budget::ledger::{
    Abandon, Admin, AmbientPayer, AnyPayer, CancelCheck, DayCap, DayReads, LedgerPolicy, Reads,
    Scope, Setup, Sweeps,
};
use budget::pg::{PgLedger, PgPool};
use budget::{CallCost, FailCost, Limit, Metered, MeteredErr, PayError, Price, Repeatable, Usd};
use sqlx::postgres::PgPoolOptions;
use sqlx::Connection;

#[derive(Debug)]
struct Reply(u64);

impl Metered for Reply {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        CallCost::stated(Usd::from_micro_usd(self.0).unwrap())
    }
}

#[derive(Debug)]
struct Wire;

impl MeteredErr for Wire {
    fn cost(&self) -> FailCost {
        FailCost::unknown()
    }
}

fn usd(micro: u64) -> Usd {
    Usd::from_micro_usd(micro).unwrap()
}

fn price(micro: u64) -> Price {
    Price::new(usd(micro)).unwrap()
}

fn nz(n: u32) -> NonZeroU32 {
    NonZeroU32::new(n).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs TEST_DATABASE_URL"]
async fn unmetered_sharding_cap_transition_and_skip_locked_sweep() {
    let url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let scratch = PgScratch::create(&url).await;
    let pool: PgPool = PgPoolOptions::new()
        .max_connections(32)
        .connect(&scratch.url())
        .await
        .unwrap();
    budget::pg::migrate(&pool).await.unwrap();

    let clock = noon();
    let payer = AmbientPayer::named("unmetered-shard-test");
    let ledger = PgLedger::open(
        pool.clone(),
        Setup {
            policy: LedgerPolicy {
                settle_concurrency: nz(16),
                ..LedgerPolicy::default()
            },
            clock: clock.clock(),
            payers: &[(AnyPayer::Ambient(payer), DayCap::Unmetered)],
        },
    )
    .await
    .unwrap();

    // 1) Fire 64 concurrent unmetered ambient calls (including 4 overruns above hold).
    let mut handles = Vec::new();
    for i in 0..64u64 {
        let spend = ledger.ambient(payer, CancelCheck::never());
        let billed: u64 = if i < 4 { 1_250 } else { 700 };
        handles.push(tokio::spawn(async move {
            spend
                .pay(price(1_000), move || async move { Ok::<_, Wire>(Reply(billed)) })
                .await
                .unwrap();
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    ledger.flush(Duration::from_secs(10)).await.unwrap();

    let expected_spent = 4 * 1_250 + 60 * 700; // 5_000 + 42_000 = 47_000
    let expected_overrun = 4 * 250; // 1_000

    let (pd_rows, shard_rows): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM budget.payer_day WHERE payer = $1),
                (SELECT count(*) FROM budget.payer_day_shard WHERE payer = $1)",
    )
    .bind(payer.uuid())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(pd_rows, 0, "unmetered payer must not write to budget.payer_day");
    assert!(
        shard_rows >= 8,
        "64 reservations should distribute across many shards, got {shard_rows}"
    );

    let today = ledger.today(AnyPayer::Ambient(payer)).await.unwrap();
    let day = today.day;
    let scope = Scope::PayerDay {
        payer: AnyPayer::Ambient(payer),
        day,
    };
    assert!(
        ledger.audit(scope).await.unwrap().is_empty(),
        "audit must be clean on sharded unmetered payer"
    );
    let adm = ledger.admission(scope).await.unwrap();
    assert_eq!(adm.counted.at_most(), usd(expected_spent));
    assert_eq!(adm.unconfirmed, Usd::ZERO);

    assert_eq!(today.ambient_overrun, usd(expected_overrun));
    assert_eq!(today.buckets.parts().stated, usd(expected_spent));

    // 2) Hold an unmetered reservation OPEN IN FLIGHT across `set_day_cap(Limited)`, then settle it
    // afterwards — verifying it updates its original shard row without drift.
    let (inflight_started_tx, inflight_started_rx) = tokio::sync::oneshot::channel::<()>();
    let (inflight_release_tx, inflight_release_rx) = tokio::sync::oneshot::channel::<()>();
    let inflight_spend = ledger.ambient(payer, CancelCheck::never());
    let inflight_handle = tokio::spawn(async move {
        inflight_spend
            .pay(price(1_000), move || async move {
                let _ = inflight_started_tx.send(());
                let _ = inflight_release_rx.await;
                Ok::<_, Wire>(Reply(600))
            })
            .await
            .unwrap();
    });
    inflight_started_rx.await.unwrap();

    // Flip payer mid-day from Unmetered -> Limited($0.051 = 51_000 µ$) while the 1_000 µ$ hold is open.
    // Combined counted while open: 47_000 + 1_000 = 48_000 µ$ (leaving 3_000 µ$ headroom).
    ledger
        .set_day_cap(AnyPayer::Ambient(payer), DayCap::Limited(usd(51_000)))
        .await
        .unwrap();

    let spend = ledger.ambient(payer, CancelCheck::never());
    // Asking for 4_500 must be refused immediately even without waiting on the in-flight 1_000 hold,
    // because settled sharded spend (47_000) + 4_500 > 51_000!
    let err = spend
        .pay(price(4_500), || async { Ok::<_, Wire>(Reply(4_500)) })
        .await
        .unwrap_err();
    match err {
        PayError::OutOfMoney(ex) => {
            assert_eq!(ex.limit, Limit::PayerDay);
            assert_eq!(ex.settled, usd(expected_spent));
            assert_eq!(ex.unconfirmed, usd(1_000));
            assert_eq!(ex.cap, usd(51_000));
        }
        other => panic!("expected OutOfMoney(PayerDay), got {other:?}"),
    }

    // Release the in-flight unmetered reservation (settles at 600 µ$ on its original shard row).
    inflight_release_tx.send(()).unwrap();
    inflight_handle.await.unwrap();
    ledger.flush(Duration::from_secs(10)).await.unwrap();
    assert!(
        ledger.audit(scope).await.unwrap().is_empty(),
        "audit must stay clean after settling an in-flight sharded row post-cap-flip"
    );

    // Asking for 2_000 fits (47_600 + 2_000 <= 51_000) and writes to budget.payer_day.
    spend
        .pay(price(2_000), || async { Ok::<_, Wire>(Reply(1_500)) })
        .await
        .unwrap();
    ledger.flush(Duration::from_secs(10)).await.unwrap();

    assert!(
        ledger.audit(scope).await.unwrap().is_empty(),
        "audit must stay clean after Unmetered -> Limited transition"
    );
    let adm2 = ledger.admission(scope).await.unwrap();
    assert_eq!(adm2.counted.at_most(), usd(expected_spent + 600 + 1_500));

    // 2b) Verify Limited -> reset_budget_period (gen > 0) -> Unmetered -> Limited preserves exact
    // generation-scoped admission and audit conservation.
    let reset_period = format!("{}|0", day.date());
    let (reset_outcome, _, _): (String, Option<String>, i64) = sqlx::query_as(
        "SELECT o_outcome, o_period, o_cap FROM budget.reset_budget_period_signed($1, $2, $3)",
    )
    .bind(payer.uuid())
    .bind(&reset_period)
    .bind(clock.now())
    .fetch_one(&pool)
    .await
    .unwrap();
    assert_eq!(reset_outcome, "reset");

    ledger
        .set_day_cap(AnyPayer::Ambient(payer), DayCap::Unmetered)
        .await
        .unwrap();
    spend
        .pay(price(1_000), || async { Ok::<_, Wire>(Reply(800)) })
        .await
        .unwrap();
    ledger.flush(Duration::from_secs(10)).await.unwrap();
    ledger
        .set_day_cap(AnyPayer::Ambient(payer), DayCap::Limited(usd(5_000)))
        .await
        .unwrap();
    let adm_gen1 = ledger.admission(scope).await.unwrap();
    assert_eq!(
        adm_gen1.counted.at_most(),
        usd(800),
        "gen=1 admission must count only post-reset spend (including sharded gen=1 rows)"
    );
    assert!(
        ledger.audit(scope).await.unwrap().is_empty(),
        "audit must stay clean after gen > 0 Unmetered -> Limited cycle"
    );

    // 3) Verify SKIP LOCKED in close_abandoned: lock one stale open row and confirm sweep skips it
    // without blocking and closes the unlocked sibling immediately.
    let mut lock_conn = sqlx::PgConnection::connect(&scratch.url()).await.unwrap();
    let open_a = uuid::Uuid::new_v4();
    let open_b = uuid::Uuid::new_v4();
    let old_ts = clock.now() - chrono::Duration::hours(2);
    for id in [open_a, open_b] {
        sqlx::query(
            "INSERT INTO budget.reservation
                (id, payer, day, day_shard, held_micro_usd, hold_kind, attempt, created_at)
             VALUES ($1, $2, $3, NULL, 100, 'flat', $4, $5)",
        )
        .bind(id)
        .bind(payer.uuid())
        .bind(day.date())
        .bind(uuid::Uuid::new_v4())
        .bind(old_ts)
        .execute(&pool)
        .await
        .unwrap();
    }
    let mut lock_tx = lock_conn.begin().await.unwrap();
    sqlx::query("SELECT 1 FROM budget.reservation WHERE id = $1 FOR NO KEY UPDATE")
        .bind(open_a)
        .execute(&mut *lock_tx)
        .await
        .unwrap();

    let t0 = Instant::now();
    let swept = ledger
        .close_abandoned(Abandon::Ambient, Duration::from_secs(60), nz(10))
        .await
        .unwrap();
    let elapsed = t0.elapsed();
    assert!(
        elapsed < Duration::from_millis(500),
        "close_abandoned blocked on locked row: {elapsed:?}"
    );
    assert_eq!(swept.closed, 1, "expected unlocked sibling to be closed");
    lock_tx.rollback().await.unwrap();

    // Now the previously locked row is free and gets closed on the next sweep.
    let swept2 = ledger
        .close_abandoned(Abandon::Ambient, Duration::from_secs(60), nz(10))
        .await
        .unwrap();
    assert_eq!(swept2.closed, 1);

    drop(ledger);
    pool.close().await;
    scratch.drop_db().await;
}
