//! The Postgres-only rows that are facts about waiting: C19 (cancel-safety), C20 (a pool of two),
//! C32 (uncommitted opens block nothing), C36 (lock timeouts), C39 (wait columns), C43 (a late
//! tombstone). The lock matrix and the statement shapes live in `pgonly/`.

mod locks;
pub(super) mod statements;

pub(super) use locks::c30;
pub(super) use statements::{c27, c29, c48};

use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::cap::{CapLedger, Spent};
use crate::config::{CancelCheck, LedgerPolicy, Setup};
use crate::cost::CallCost;
use crate::engine::{Attempt, Engine, Weighed, NotSent, Reserve, Route};
use crate::ids::{AmbientPayer, AnyPayer, DayCap, WorkKey};
use crate::pg::PgLedger;
use crate::reads::{Admin, Charge, Counted, Reads, Scope};
use crate::spend::Spend;

use super::fixture::{suite_policy, Fixture};
use super::kit::*;
use super::spans::SpanLog;

/// `SELECT 1 FROM budget.<table> WHERE <key> = $1 FOR <mode>`: the statement a second connection
/// uses to hold one counter row.
fn lock_sql(table: &str, key: &str, mode: &str) -> String {
    format!("SELECT 1 FROM budget.{table} WHERE {key} = $1 FOR {mode}")
}

/// Opens a transaction on the fixture's pool and holds the row `sql` locks until it ends.
async fn hold_rows(fx: &Fixture, sql: &str, id: Uuid) -> Transaction<'static, Postgres> {
    let mut tx = fx.pg().pool.begin().await.must();
    sqlx::query(sql)
        .bind(id)
        .fetch_all(&mut *tx)
        .await
        .must_with("hold the row");
    tx
}

async fn pool_of(fx: &Fixture, connections: u32, acquire: Duration) -> PgPool {
    PgPoolOptions::new()
        .max_connections(connections)
        .acquire_timeout(acquire)
        .connect(&fx.pg().scratch.url())
        .await
        .must_with("connect a second pool to the scratch database")
}

/// A second ledger over the same database, under the suite's policy with `tune` applied.
async fn ledger_on(
    fx: &Fixture,
    pool: PgPool,
    payers: &[(AnyPayer, DayCap)],
    tune: impl FnOnce(&mut LedgerPolicy),
) -> Arc<PgLedger> {
    let mut policy = suite_policy();
    policy.settle_concurrency = nz(1);
    tune(&mut policy);
    PgLedger::open(
        pool,
        Setup {
            policy,
            clock: fx.clock.clock(),
            payers,
        },
    )
    .await
    .must_with("open a second ledger")
}

pub(super) async fn c19(fx: &Fixture) {
    // cancel-safety: drop a reserve future at many points after it was sent; once quiet there is no
    // row or one open hold, and audit sees no drift, on the ambient route and on a nested cap.
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let u = fx.unit(usd(1_000_000), usd(500_000)).await;
    for route in [Route::Ambient(p), u.route()] {
        for micros in [0u64, 50, 100, 200, 400, 800, 1_500, 3_000] {
            for _ in 0..4 {
                let attempt = Attempt::new();
                // Whether the future finishes or is dropped is the point: both must leave the books
                // whole.
                match tokio::time::timeout(
                    Duration::from_micros(micros),
                    fx.engine
                        .reserve(new_key(), hold(10), &route, &attempt, Weighed::AtTheLimit, None),
                )
                .await
                {
                    Ok(_) | Err(_) => {}
                }
            }
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    let day = super::kit::today(fx);
    for of in [
        Counted::PayerDay(p.into(), day),
        Counted::PayerDay(u.payer.into(), day),
        Counted::Allowance(u.aid),
        Counted::Meter(u.root),
        Counted::Meter(u.leaf),
    ] {
        let a = fx.ledger.audit_at(of).await.must();
        assert_eq!(a, vec![], "{of:?}");
    }
    let b = fx.ledger.spend_at(Counted::Allowance(u.aid)).await.must();
    assert!(b.parts().reservations <= 32 && b.parts().held_calls == b.parts().reservations);
}

pub(super) async fn c20(fx: &Fixture) {
    // A pool of two (the floor): 8 concurrent reserve/settle pairs and a `spend` all finish.
    let p = AmbientPayer::named("tiny-pool");
    let pool = pool_of(fx, 2, Duration::from_secs(20)).await;
    let ledger = ledger_on(
        fx,
        pool,
        &[(AnyPayer::Ambient(p), DayCap::Unmetered)],
        |_| {},
    )
    .await;
    let spend = ledger.ambient(p, CancelCheck::never());
    let n = count();
    let pairs = futures_util::future::join_all((0..8).map(|_| {
        let spend = spend.clone();
        let n = n.clone();
        async move {
            spend
                .pay(price(10), ok_with(CallCost::stated(usd(5)), &n))
                .await
                .map(|_| ())
        }
    }));
    let read = ledger.spend(Scope::PayerDay {
        payer: p.into(),
        day: super::kit::today(fx),
    });
    let (results, read) = within("a pool of two", async {
        futures_util::future::join(pairs, read).await
    })
    .await;
    assert!(results.iter().all(Result::is_ok));
    read.must();
    ledger.flush(Duration::from_secs(20)).await.must();

    // `allowance`, `with_work`'s open and its seal each use ONE connection and never take a second
    // while holding one: with one of the two connections held by this check, the other is all they
    // may ever need. A function that took a second connection would wait out the acquire timeout.
    let pool = pool_of(fx, 2, Duration::from_millis(1_500)).await;
    let ledger = ledger_on(fx, pool.clone(), &[], |_| {}).await;
    let payer = crate::fakes::test_payer();
    ledger
        .create_payer(payer, DayCap::Unmetered)
        .await
        .must_with("create the payer");
    let held = pool.acquire().await.must_with("hold one connection");
    let (a, b) = (
        crate::fakes::test_allowance_key(),
        crate::fakes::test_allowance_key(),
    );
    let (ra, rb) = within(
        "two allowances on one free connection",
        futures_util::future::join(
            ledger.allowance(payer, &a, usd(1_000_000)),
            ledger.allowance(payer, &b, usd(1_000_000)),
        ),
    )
    .await;
    let (alw_a, alw_b) = (ra.must(), rb.must());
    let (ca, cb) = within(
        "two caps (open and seal) on one free connection",
        futures_util::future::join(
            alw_a.with_work(&WorkKey::from(Uuid::new_v4()), |_spend| async {}),
            alw_b.with_work(&WorkKey::from(Uuid::new_v4()), |spend| async move {
                // a nested open and seal, too
                spend.with_cap(usd(10), |_inner| async {}).await.map(|_| ())
            }),
        ),
    )
    .await;
    assert!(matches!(ca.must().cap_spent, Spent::Sealed(_)));
    assert_eq!(cb.must().value, Ok(()));
    drop(held);
    // A dropped connection goes back to the pool on a task of its own: wait for it, so what the
    // closure sees below is the ledger's doing alone.
    within("the pool to settle", async {
        while usize::try_from(pool.size()).must() != pool.num_idle() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;

    // The app's closure holds no connection and no lock: it takes BOTH pool connections at once (a
    // connection held across it would starve the second acquire), and then pays.
    let p2 = pool.clone();
    let n = count();
    let n2 = n.clone();
    let capped = alw_a
        .with_work(
            &WorkKey::from(Uuid::new_v4()),
            move |spend: Spend| async move {
                let c1 = p2.acquire().await.map_err(|_cause| "first connection")?;
                let c2 = p2.acquire().await.map_err(|_cause| "second connection")?;
                drop((c1, c2));
                spend
                    .pay(price(10), ok_with(CallCost::stated(usd(5)), &n2))
                    .await
                    .map_err(|_cause| "pay")?;
                Ok::<_, &str>(())
            },
        )
        .await
        .must();
    capped
        .value
        .must_with("the closure ran with the whole pool to itself");
    assert_eq!(seen(&n), 1);
    ledger.flush(Duration::from_secs(20)).await.must();
}

pub(super) async fn c32(fx: &Fixture) {
    // An uncommitted insert of a second attempt's root cap (the statement `open_cap` runs) and an
    // uncommitted grant (the statements `grant` runs, advisory lock included) do not block 16
    // parallel reserves on that allowance: counter rows are locked FOR NO KEY UPDATE, which does not
    // conflict with the FOR KEY SHARE those inserts take through their foreign keys.
    let u = fx.unit(usd(1_000_000), usd(500_000)).await;
    let route = u.route();
    let second = WorkKey::from(Uuid::new_v4());
    let mut tx = fx.pg().pool.begin().await.must();
    sqlx::query(
        "INSERT INTO budget.meter (meter, allowance, state, depth, work_key, opened_at)
         VALUES ($1, $2, 'open', 0, $3, $4) ON CONFLICT (meter) DO NOTHING RETURNING meter",
    )
    .bind(second.meter())
    .bind(u.aid)
    .bind(second.uuid())
    .bind(fx.clock.now())
    .fetch_all(&mut *tx)
    .await
    .must();
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))")
        .bind(u.aid.uuid().to_string())
        .execute(&mut *tx)
        .await
        .must();
    sqlx::query(
        "INSERT INTO budget.grant (allowance, seq, add_micro_usd, idempotency_key, granted_at)
         SELECT $1, coalesce(max(seq), 0) + 1, 5, 'held', $2 FROM budget.grant WHERE allowance = $1",
    )
    .bind(u.aid)
    .bind(fx.clock.now())
    .execute(&mut *tx)
    .await
    .must();
    let results = within(
        "16 parallel reserves beside an open insert and an open grant",
        futures_util::future::join_all(
            (0..16).map(|_| async { reserve_raw(fx, &route, new_key(), hold(10)).await.1 }),
        ),
    )
    .await;
    assert!(
        results
            .iter()
            .all(|r| matches!(r, Ok(Reserve::Admitted(_)))),
        "{results:?}"
    );
    tx.rollback().await.must();
}

pub(super) async fn c36(fx: &Fixture) {
    // Lock timeouts: another connection holds the allowance row; `reserve` returns LockTimeout
    // within its bound; `settle(Stated)` and `void` under the same hold wait, then complete. Past
    // `settle_lock_timeout` a settle fails LockTimeout and the outbox re-submits it.
    let pool = pool_of(fx, 8, Duration::from_secs(10)).await;
    let fast = ledger_on(fx, pool, &[], |p| {
        p.reserve_lock_timeout_ms = nz(300);
    })
    .await;
    let u = fx.unit(usd(1_000_000), usd(500_000)).await;
    let route = u.route();
    let held = admit(fx, &route, 100).await;
    let to_void = admit(fx, &route, 100).await;
    let tx = hold_rows(
        fx,
        &lock_sql("allowance", "allowance", "UPDATE"),
        u.aid.uuid(),
    )
    .await;
    let engine = fast.engine();
    let attempt = Attempt::new();
    let mut reserving = Box::pin(engine.reserve(
        new_key(),
        hold(1),
        &route,
        &attempt,
        Weighed::AtTheLimit,
        None,
    ));
    assert!(
        tokio::time::timeout(Duration::from_millis(150), &mut reserving)
            .await
            .is_err(),
        "reserve waits for the lock, it does not fail early"
    );
    let r = tokio::time::timeout(Duration::from_millis(1_500), reserving)
        .await
        .must_with("reserve is bounded by reserve_lock_timeout plus slack");
    assert!(
        matches!(
            r,
            Err(crate::engine::ReserveError::Ledger(
                crate::errors::LedgerFault::Busy {
                    sqlstate: crate::errors::Sqlstate::Code(c)
                }
            )) if &c == b"55P03"
        ),
        "{r:?}"
    );
    // settle and void wait (their bound is `settle_lock_timeout`) and then complete
    let ticket = held.ticket.clone();
    let s = tokio::spawn({
        let engine = engine.clone();
        async move { engine.settle(&ticket, stated(40)).await }
    });
    let v = tokio::spawn({
        let engine = engine.clone();
        let (id, h, proof) = (to_void.id, to_void.hold, to_void.proof());
        async move { engine.void(id, h, &route, proof).await }
    });
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        !s.is_finished() && !v.is_finished(),
        "settle and void wait under the hold"
    );
    tx.rollback().await.must();
    assert!(s.await.must().is_ok());
    assert!(v.await.must().is_ok());
    settle_past_its_lock_bound(fx).await;
}

/// The other half of C36: a settle that waits LONGER than `settle_lock_timeout` is refused
/// `LockTimeout` (the row is untouched), and the outbox re-submits it until it lands, so the
/// charge is delayed, never dropped.
async fn settle_past_its_lock_bound(fx: &Fixture) {
    const BOUND: Duration = Duration::from_millis(300);
    let payer = AmbientPayer::named("settle-past-its-bound");
    let pool = pool_of(fx, 8, Duration::from_secs(10)).await;
    let ledger = ledger_on(
        fx,
        pool,
        &[(AnyPayer::Ambient(payer), DayCap::Unmetered)],
        |p| p.settle_lock_timeout_ms = nz(300),
    )
    .await;

    // The engine's own answer: held past the bound, the settle fails LockTimeout and writes nothing.
    let u = fx.unit(usd(1_000_000), usd(500_000)).await;
    let open = admit(fx, &u.route(), 100).await;
    let tx = hold_rows(
        fx,
        &lock_sql("allowance", "allowance", "NO KEY UPDATE"),
        u.aid.uuid(),
    )
    .await;
    let engine = ledger.engine();
    let mut settling = Box::pin(engine.settle(&open.ticket, stated(40)));
    assert!(
        tokio::time::timeout(BOUND / 2, &mut settling).await.is_err(),
        "the settle waits for the lock, it does not fail early"
    );
    let refused = tokio::time::timeout(BOUND * 3, settling)
        .await
        .must_with("the settle is bounded by settle_lock_timeout plus slack");
    assert!(
        matches!(
            refused,
            Err(crate::engine::SettleError::Ledger(
                crate::errors::LedgerFault::Busy {
                    sqlstate: crate::errors::Sqlstate::Code(c)
                }
            )) if &c == b"55P03"
        ),
        "{refused:?}"
    );
    tx.rollback().await.must();
    assert!(
        matches!(charge(fx, open.id).await, Charge::Held(_)),
        "a settle that timed out wrote nothing"
    );

    // Through `pay`: the caller has its answer before the settle runs, the settle times out against
    // the held payer_day row, the outbox keeps it, and it lands once the row is free.
    let spend = ledger.ambient(payer, CancelCheck::never());
    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (go_tx, go_rx) = tokio::sync::oneshot::channel::<()>();
    let paid = tokio::spawn(async move {
        spend
            .pay(price(100), move || async move {
                crate::util::sent_or_gone(started_tx.send(()));
                crate::util::sent_or_gone(go_rx.await);
                Ok::<R, F>(R(CallCost::stated(usd(40))))
            })
            .await
    });
    started_rx.await.must_with("the call started");
    let tx = hold_rows(
        fx,
        &lock_sql("payer_day_shard", "payer", "NO KEY UPDATE"),
        payer.uuid(),
    )
    .await;
    assert!(go_tx.send(()).is_ok(), "the call is waiting for its release");
    let billed = paid.await.must().must_with("pay answers before its settle lands");
    tokio::time::sleep(BOUND * 2).await;
    let stuck = ledger.flush(Duration::from_millis(50)).await;
    assert!(
        matches!(stuck, Err(crate::config::Pending { settles: 1, .. })),
        "the timed-out settle waits in the outbox: {stuck:?}"
    );
    assert!(
        matches!(charge(fx, billed.paid_ref.id()).await, Charge::Held(_)),
        "still the hold while the row is locked"
    );
    tx.rollback().await.must();
    within("the outbox lands the settle", ledger.flush(Duration::from_secs(10)))
        .await
        .must();
    assert_eq!(
        charge(fx, billed.paid_ref.id()).await,
        Charge::Stated(usd(40))
    );
}

pub(super) async fn c39(fx: &Fixture) {
    // The wait columns name the row that waited: with another connection holding ONE of allowance,
    // meter or payer_day, reserve, settle and void each report that wait over 150 ms and the other
    // two near zero.
    let payer = fx.capped_payer(DayCap::Limited(usd(10_000_000))).await;
    let u = fx.unit_for(payer, usd(1_000_000), usd(500_000)).await;
    let route = u.route();
    let log = SpanLog::default();
    let guard = log.install();
    let mut open = Vec::new();
    for _ in 0..6 {
        open.push(admit(fx, &route, 100).await);
    }
    let mut open = open.into_iter();
    let holds = [
        ("allowance", "allowance", u.aid.uuid(), "wait_allowance_ms"),
        ("meter", "meter", u.leaf.uuid(), "wait_meter_ms"),
        ("payer_day", "payer", u.payer.uuid(), "wait_day_ms"),
    ];
    let fields = ["wait_allowance_ms", "wait_meter_ms", "wait_day_ms"];
    for (table, key, id, waited) in holds {
        for call in ["budget.reserve", "budget.settle", "budget.void"] {
            let tx = hold_rows(fx, &lock_sql(table, key, "NO KEY UPDATE"), id).await;
            let engine = fx.engine();
            let row = if call == "budget.reserve" {
                None
            } else {
                Some(open.next().must())
            };
            let pending = tokio::spawn(async move {
                match call {
                    "budget.reserve" => engine
                        .reserve(new_key(), hold(5), &route, &Attempt::new(), Weighed::AtTheLimit, None)
                        .await
                        .map(|_| ())
                        .map_err(|e| format!("{e:?}")),
                    "budget.settle" => engine
                        .settle(&row.must().ticket, stated(40))
                        .await
                        .map(|_| ())
                        .map_err(|e| format!("{e:?}")),
                    _ => {
                        let row = row.must();
                        engine
                            .void(row.id, row.hold, &route, row.proof())
                            .await
                            .map(|_| ())
                            .map_err(|e| format!("{e:?}"))
                    }
                }
            });
            tokio::time::sleep(Duration::from_millis(250)).await;
            tx.rollback().await.must();
            pending.await.must().must();
            for field in fields {
                let ms = log
                    .field(call, field)
                    .must_with("the wait column is recorded");
                if field == waited {
                    assert!(ms >= 150.0, "{call}: {field} with {table} held: {ms}");
                } else {
                    assert!(ms < 100.0, "{call}: {field} with {table} held: {ms}");
                }
            }
        }
    }
    drop(guard);
}

/// Waits until a backend is blocked on a lock inside a statement mentioning `func`.
async fn blocked_in(fx: &Fixture, func: &str) {
    within("the call to block", async {
        loop {
            let n: i64 = sqlx::query(
                "SELECT count(*) FROM pg_stat_activity
                  WHERE wait_event_type = 'Lock' AND query LIKE '%' || $1 || '%' AND pid <> pg_backend_pid()",
            )
            .bind(func)
            .fetch_one(&fx.pg().pool)
            .await
            .must()
            .get(0);
            if n >= 1 {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

pub(super) async fn c43(fx: &Fixture) {
    // reserve against a late tombstone, deterministic: X holds the allowance row; `reserve(id)`
    // blocks at the counter locks (its step-1 lookup found nothing); Y voids the id (a tombstone
    // takes no counter lock) and commits; X releases. reserve returns Replayed{Voided}; every
    // counter is unchanged; one row; audit clean.
    let u = fx.unit(usd(1_000_000), usd(500_000)).await;
    let route = u.route();
    let day = super::kit::today(fx);
    let counters = || async {
        let mut all = Vec::new();
        for of in [
            Counted::Allowance(u.aid),
            Counted::Meter(u.root),
            Counted::Meter(u.leaf),
            Counted::PayerDay(u.payer.into(), day),
        ] {
            all.push(fx.ledger.admission_at(of).await.must());
        }
        all
    };
    let before = counters().await;
    let id = new_key();
    let tx = hold_rows(
        fx,
        &lock_sql("allowance", "allowance", "NO KEY UPDATE"),
        u.aid.uuid(),
    )
    .await;
    let reserving = tokio::spawn({
        let engine = fx.engine();
        async move {
            engine
                .reserve(id, hold(77), &route, &Attempt::new(), Weighed::AtTheLimit, None)
                .await
        }
    });
    blocked_in(fx, "budget.reserve").await;
    let y = Attempt::new();
    let v = fx
        .engine
        .void(id, hold(77), &route, NotSent::by_attempt(&y))
        .await
        .must();
    assert_eq!(v, crate::engine::Voided::Tombstoned);
    tx.commit().await.must();
    let got = reserving.await.must();
    assert!(
        matches!(&got, Ok(Reserve::Replayed(r)) if r.charge == Charge::Voided),
        "{got:?}"
    );
    assert_eq!(
        before,
        counters().await,
        "the counters are untouched: the insert decides them"
    );
    let rows = fx.ledger.spend_at(Counted::Meter(u.leaf)).await.must();
    assert_eq!(rows.parts().reservations, 1);

    // The mirror: a reserve that is still uncommitted (it holds the row, the locks and the counter
    // bumps) when `void` reads no row. The tombstone insert waits on the reserve's row, finds it
    // conflicting once it commits, and then releases that very hold (same attempt): counters back
    // to zero, one Voided row.
    let id2 = new_key();
    let a = Attempt::new();
    let (ambient, payer, meter): (bool, Option<Uuid>, Option<Uuid>) =
        (false, None, Some(u.leaf.uuid()));
    let mut x = fx.pg().pool.begin().await.must();
    let outcome: String =
        sqlx::query("SELECT o_outcome FROM budget.reserve($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)")
            .bind(id2)
            .bind(ambient)
            .bind(payer)
            .bind(meter)
            .bind(hold(77).amount().col())
            .bind("flat")
            .bind(NotSent::by_attempt(&a).attempt())
            .bind(fx.clock.now())
            .bind(2_000_i32)
            .bind(None::<i64>)
            .fetch_one(&mut *x)
            .await
            .must()
            .get(0);
    assert_eq!(outcome, "admitted");
    let voiding = tokio::spawn({
        let engine = fx.engine();
        let proof = NotSent::by_attempt(&a);
        async move { engine.void(id2, hold(77), &route, proof).await }
    });
    blocked_in(fx, "budget.void").await;
    x.commit().await.must();
    let v = voiding.await.must().must();
    assert_eq!(v, crate::engine::Voided::Released { held: usd(77) });
    assert_eq!(before, counters().await, "released in full: counters back");
    let costs = fx.ledger.cost_of(&[id2]).await.must();
    assert_eq!(costs.first().copied(), Some(Some(Charge::Voided)));
    let rows = fx.ledger.spend_at(Counted::Meter(u.leaf)).await.must();
    assert_eq!(
        rows.parts().reservations,
        2,
        "the tombstone and the released hold"
    );
    let audit = fx.ledger.audit_at(Counted::Allowance(u.aid)).await.must();
    assert_eq!(audit, vec![]);
}
