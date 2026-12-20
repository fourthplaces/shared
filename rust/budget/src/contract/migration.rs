//! C85: budget's tables come up in steps, and a database that already holds money keeps every row through the next step. A database
//! that is behind this build is refused at `PgLedger::open`, by the step it lacks, rather than at its first paid call.
//!
//! The check builds a database the way an older build left it: step 0001 only, with a payer, an allowance and a cap on it, one
//! settled call and one call still in flight. It also pins what `budget::pg::migrate` keys each step on: `to_regclass` finds the
//! composite type step 0002 makes (a Postgres that did not would run 0002 again and fail on the type that is there), and `to_regproc`
//! finds the function step 0003 makes, which is the only thing 0003 adds that the question can see: it replaces a function, and a
//! replaced function leaves no relation behind. A database that stopped at 0002 is refused by the step it lacks, and takes only the steps
//! from there. Step 0004 (the wallet) makes tables, which `to_regclass` finds. Step 0009 (soft allocation) creates the trigger
//! function `budget.guard_allowance_mode`, which `to_regproc` finds. Step 0010 (actual-cost lines) creates the trigger
//! function `budget.guard_actual_cost_line`, which `to_regproc` finds.

use std::sync::Arc;
use std::time::Duration;

use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Row};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::config::{CancelCheck, Setup};
use crate::cost::CallCost;
use crate::engine::{Attempt, Engine, Reserve, Route, Ticket, Weighed};
use crate::errors::{OpenError, PayError};
use crate::hub::CapCount;
use crate::ids::{AllowanceId, AllowanceKey, AnyPayer, DayCap, PaidRef, Payer, ReservationId, WorkKey};
use crate::pg::{PgCore, PgLedger};
use crate::reads::{Counted, Reads, Scope};
use crate::spend::{Admit, Spend};
use crate::usd::HoldKind;

use super::fixture::{suite_policy, Fixture, PgScratch, ReadsById};
use super::kit::*;
use super::work::Worker;

const BASELINE: &str = include_str!("../../migrations/0001_baseline.sql");
const STARTED_JOBS: &str = include_str!("../../migrations/0002_started_jobs.sql");
const NESTED_CAP: &str = include_str!("../../migrations/0003_nested_cap_is_hard.sql");
const WALLET: &str = include_str!("../../migrations/0004_wallet.sql");
const DAY_CAP: &str = include_str!("../../migrations/0005_day_cap_is_hard.sql");
const NAMED_WORK: &str = include_str!("../../migrations/0006_named_work.sql");

pub(super) async fn c85(fx: &Fixture) {
    a_database_with_money_in_it_takes_the_next_step_and_keeps_every_row(fx).await;
    a_database_that_is_behind_is_refused_at_open_by_the_step_it_lacks(fx).await;
}

/// A scratch database with step 0001 applied and nothing else.
async fn at_baseline(fx: &Fixture) -> (PgScratch, PgPool) {
    let scratch = fx.pg().scratch.sibling().await;
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .acquire_timeout(Duration::from_secs(10))
        .connect(&scratch.url())
        .await
        .must_with("connect to the sibling database");
    sqlx::raw_sql(BASELINE)
        .execute(&pool)
        .await
        .must_with("apply step 0001");
    (scratch, pool)
}

fn setup(fx: &Fixture) -> Setup<'static> {
    Setup {
        policy: suite_policy(),
        clock: fx.clock.clock(),
        payers: &[],
    }
}

/// Every row of every table budget has, as Postgres prints it, but for columns steps 0006, 0008, 0009, 0010, 0013, 0014, and 0016 add:
/// `opened_by` (meter, step 0006), `generation` (payer_day + reservation, step 0008), `is_soft` (allowance, step 0009),
/// `actual_cost` (line, step 0010), `transferred_in` / `transferred_out` (wallet, step 0013), `closed_work_hold` (line, step 0014),
/// and `day_shard` (reservation, step 0016).
/// Excluding them keeps before/after comparisons valid across those steps.
async fn snapshot(pool: &PgPool) -> Vec<String> {
    rows_as(pool, "(to_jsonb(t) - 'opened_by' - 'generation' - 'is_soft' - 'actual_cost' - 'transferred_in' - 'transferred_out' - 'closed_work_hold' - 'day_shard')::text").await
}

/// Every row of every table, excluding `generation` (step 0008), `is_soft` (step 0009), `actual_cost` (step 0010),
/// `closed_work_hold` (line, step 0014), and `day_shard` (reservation, step 0016).
/// Used by c106, which starts after step 0006 so `opened_by` already exists and must be compared verbatim.
async fn snapshot_no_generation(pool: &PgPool) -> Vec<String> {
    rows_as(pool, "(to_jsonb(t) - 'generation' - 'is_soft' - 'actual_cost' - 'closed_work_hold' - 'day_shard')::text").await
}

/// Opens an allowance against a schema that pre-dates step 0009, which added `is_soft`.
/// The modern `open_in` INSERT names `is_soft` and fails with 42703 on the old schema;
/// this helper uses the historical column list (allowance, payer, opened_at) so fixture
/// databases stopped before 0009 can be seeded with the same two-step CTE pattern.
async fn open_allowance_historical(pool: &PgPool, payer: Payer, key: &AllowanceKey, amount_col: i64) -> AllowanceId {
    let id = key.allowance();
    sqlx::query(
        "WITH ins AS (
             INSERT INTO budget.allowance (allowance, payer, opened_at) VALUES ($1, $2, CURRENT_TIMESTAMP)
             ON CONFLICT DO NOTHING RETURNING allowance)
         INSERT INTO budget.grant (allowance, seq, add_micro_usd, granted_at)
         SELECT allowance, 1, $3, CURRENT_TIMESTAMP FROM ins",
    )
    .bind(id)
    .bind(payer)
    .bind(amount_col)
    .execute(pool)
    .await
    .must_with("open allowance with historical schema (no is_soft)");
    id
}

/// Each row of each table, printed by `row`, so "untouched" means what `row` prints and not the few columns a check thought of. The
/// tables are read from the catalog, so a table a later step adds is in the snapshot without anyone remembering to list it.
async fn rows_as(pool: &PgPool, row: &str) -> Vec<String> {
    let tables: Vec<String> = sqlx::query_scalar(
        "SELECT table_name::text FROM information_schema.tables
          WHERE table_schema = 'budget' AND table_type = 'BASE TABLE' ORDER BY 1",
    )
    .fetch_all(pool)
    .await
    .must_with("list budget's tables");
    assert!(tables.len() >= 6, "the tables are there to snapshot: {tables:?}");
    let mut all = Vec::new();
    for table in tables {
        let rows: Vec<String> = sqlx::query_scalar(&format!(
            "SELECT {row} FROM budget.\"{table}\" t ORDER BY 1"
        ))
        .fetch_all(pool)
        .await
        .must_with("snapshot a table");
        all.extend(rows.into_iter().map(|r| format!("{table}: {r}")));
    }
    all
}

/// The one thing the new column may say of a row from before it: that a callback opened it, which is what happened.
async fn every_meter_is_a_callbacks(pool: &PgPool) {
    let (rows, callback): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE opened_by = 'callback') FROM budget.meter",
    )
    .fetch_one(pool)
    .await
    .must();
    assert!(rows > 0 && rows == callback, "{callback} of {rows} old meters read as a callback's");
}

async fn a_database_with_money_in_it_takes_the_next_step_and_keeps_every_row(fx: &Fixture) {
    let (scratch, pool) = at_baseline(fx).await;
    // The engine's own opening statements do not depend on step 0002, so they put the payer, the allowance and the cap on a
    // baseline database exactly as the older build would have.
    let core = Arc::new(PgCore {
        pool: pool.clone(),
        policy: suite_policy(),
        clock: fx.clock.clock(),
        permits: Semaphore::new(2),
    });
    let payer = crate::fakes::test_payer();
    crate::pg::declare_payer(&core, AnyPayer::Capped(payer), DayCap::Limited(usd(100_000)))
        .await
        .must();
    let akey = crate::fakes::test_allowance_key();
    let aid = open_allowance_historical(&pool, payer, &akey, usd(50_000).col()).await;
    let work = WorkKey::from(Uuid::new_v4());
    let meter = core.open_cap(aid, &work).await.must();
    // Step 0001's `reserve` takes nine arguments; the call that exists now takes ten, so the older build's reserves are made by hand.
    let held = |id: ReservationId, micro: i64| {
        let pool = pool.clone();
        let now = fx.clock.now();
        async move {
            let row = sqlx::query("SELECT o_outcome FROM budget.reserve($1,$2,$3,$4,$5,$6,$7,$8,$9)")
                .bind(id)
                .bind(false)
                .bind(None::<Uuid>)
                .bind(meter.uuid())
                .bind(micro)
                .bind(HoldKind::Flat.as_col())
                .bind(Uuid::new_v4())
                .bind(now)
                .bind(2_000_i32)
                .fetch_one(&pool)
                .await
                .must_with("a reserve under step 0001");
            assert_eq!(row.get::<String, _>(0), "admitted");
        }
    };
    let settled_id = new_key();
    held(settled_id, 100).await;
    core.settle(
        &Ticket {
            paid_ref: PaidRef::new(settled_id),
        },
        stated(40),
    )
    .await
    .must();
    held(new_key(), 100).await;

    let before = snapshot(&pool).await;
    assert_eq!(
        before.iter().filter(|r| r.starts_with("reservation: ")).count(),
        2,
        "a settled call and a call in flight"
    );

    // The steps after the baseline run, in order, and only they.
    assert_eq!(
        crate::pg::migrate(&pool).await.must(),
        vec![
            "0002_started_jobs",
            "0003_nested_cap_is_hard",
            "0004_wallet",
            "0005_day_cap_is_hard",
            "0006_named_work",
            "0007_day_refusal",
            "0008_budget_period",
            "0009_soft_allocation",
            "0010_actual_cost_lines",
            "0011_reserved_purchases",
            "0012_purchase_overruns",
            "0013_credit_transfer",
            "0014_closed_work_hold",
            "0015_day_admission_and_reset_remaining",
            "0016_payer_day_shard",
        ]
    );
    let after = snapshot(&pool).await;
    let moved: Vec<_> = before.iter().zip(&after).filter(|(was, is)| was != is).collect();
    assert!(
        before.len() == after.len() && moved.is_empty(),
        "the step moved a row or a counter: {moved:#?}"
    );
    // Step 0009 adds is_soft = false to every pre-existing allowance; none become soft.
    let soft_allowances: i64 = sqlx::query_scalar("SELECT count(*) FROM budget.allowance WHERE is_soft")
        .fetch_one(&pool)
        .await
        .must();
    assert_eq!(soft_allowances, 0, "all pre-existing allowances remain hard (is_soft = false)");
    every_meter_is_a_callbacks(&pool).await;
    // Run again, it finds its step already there: `to_regclass` sees the composite type step 0002 makes. If it did not, this would run the
    // file a second time and fail on the type.
    assert!(crate::pg::migrate(&pool).await.must().is_empty());
    let found: bool = sqlx::query_scalar("SELECT to_regclass('budget.verdict') IS NOT NULL")
        .fetch_one(&pool)
        .await
        .must();
    assert!(found, "to_regclass does not find the composite type");
    // Step 0003 makes a function, which is in `pg_proc` and not `pg_class`: `to_regclass` is blind to it and `to_regproc` is not.
    let (as_relation, as_function): (bool, bool) = sqlx::query_as(
        "SELECT to_regclass('budget.meter_verdict') IS NOT NULL, to_regproc('budget.meter_verdict') IS NOT NULL",
    )
    .fetch_one(&pool)
    .await
    .must();
    assert!(!as_relation && as_function, "the function step 0003 makes is found as a function and not as a relation");
    // Step 0004 makes tables, which are relations: the question that skips a step sees the wallet.
    let wallet: bool = sqlx::query_scalar("SELECT to_regclass('budget.wallet') IS NOT NULL")
        .fetch_one(&pool)
        .await
        .must();
    assert!(wallet, "to_regclass does not find the wallet table step 0004 makes");

    // The older build's money still adds up, and the ledger the new build opens on it spends and starts a job.
    let ledger = PgLedger::open(pool.clone(), setup(fx)).await.must();
    let audits = [
        ledger.audit(Scope::Allowance(akey)).await.must(),
        ledger.audit(Scope::Cap(work)).await.must(),
        ledger
            .audit(Scope::PayerDay {
                payer: AnyPayer::Capped(payer),
                day: today(fx),
            })
            .await
            .must(),
    ];
    assert!(audits.iter().all(Vec::is_empty), "{audits:?}");
    let spend = Spend::new(
        ledger.engine(),
        Route::Cap(meter),
        CancelCheck::never(),
        ledger.hub(),
        vec![Arc::new(CapCount::for_meter(meter))],
        Admit::Plain,
    );
    let ran = count();
    spend
        .pay(price(10), ok_with(CallCost::stated(usd(10)), &ran))
        .await
        .must_with("a plain pay on a database that took the step");
    let started = {
        let ran = ran.clone();
        spend
            .with_room(hold(10), move |job| async move {
                job.pay(price(10), ok_with(CallCost::stated(usd(10)), &ran))
                    .await
                    .is_ok()
            })
            .await
            .must_with("a started job on a database that took the step")
    };
    assert!(started);
    ledger
        .flush(Duration::from_secs(10))
        .await
        .must_with("the ledger drained");
    // 40 settled, 100 still held, and the two calls just made.
    let counted = ledger.admission_at(Counted::Meter(meter)).await.must();
    assert_eq!(counted.counted.at_most(), usd(40 + 100 + 10 + 10));
    assert!(ledger.audit(Scope::Cap(work)).await.must().is_empty());

    drop(spend);
    drop(ledger);
    drop(core);
    pool.close().await;
    scratch.drop_db().await;
}

async fn a_database_that_is_behind_is_refused_at_open_by_the_step_it_lacks(fx: &Fixture) {
    // Step 0001 only: the tables are there, the function the new build calls is not. The refusal names the step, and writes nothing,
    // even with a payer to declare.
    let (scratch, pool) = at_baseline(fx).await;
    let payer = crate::ids::AmbientPayer::named("behind");
    let refused = PgLedger::open(
        pool.clone(),
        Setup {
            payers: &[(AnyPayer::Ambient(payer), DayCap::Unmetered)],
            ..setup(fx)
        },
    )
    .await
    .must_err();
    assert_eq!(
        refused,
        OpenError::MigrationMissing {
            name: "0002_started_jobs"
        }
    );
    let declared: i64 = sqlx::query_scalar("SELECT count(*) FROM budget.payer")
        .fetch_one(&pool)
        .await
        .must();
    assert_eq!(declared, 0, "a refused open declared a payer");
    pool.close().await;
    scratch.drop_db().await;

    // Steps 0001 and 0002 only: the decision is there and is the old one. The refusal names step 0003, the first step it lacks, and
    // `migrate` then runs that step alone: the type step 0002 made is found, so 0002 is not run a second time.
    let (scratch, pool) = at_baseline(fx).await;
    sqlx::raw_sql(STARTED_JOBS)
        .execute(&pool)
        .await
        .must_with("apply step 0002");
    let refused = PgLedger::open(pool.clone(), setup(fx)).await.must_err();
    assert_eq!(
        refused,
        OpenError::MigrationMissing {
            name: "0003_nested_cap_is_hard"
        }
    );
    assert_eq!(
        crate::pg::migrate(&pool).await.must(),
        vec![
            "0003_nested_cap_is_hard",
            "0004_wallet",
            "0005_day_cap_is_hard",
            "0006_named_work",
            "0007_day_refusal",
            "0008_budget_period",
            "0009_soft_allocation",
            "0010_actual_cost_lines",
            "0011_reserved_purchases",
            "0012_purchase_overruns",
            "0013_credit_transfer",
            "0014_closed_work_hold",
            "0015_day_admission_and_reset_remaining",
            "0016_payer_day_shard",
        ]
    );
    assert!(crate::pg::migrate(&pool).await.must().is_empty());
    drop(PgLedger::open(pool.clone(), setup(fx)).await.must());
    pool.close().await;
    scratch.drop_db().await;

    // Steps 0001 to 0003: everything but the wallet is there, and the refusal names the wallet. `migrate` runs that step alone and the
    // wallet comes up empty, beside money that was already here.
    let (scratch, pool) = at_baseline(fx).await;
    sqlx::raw_sql(STARTED_JOBS)
        .execute(&pool)
        .await
        .must_with("apply step 0002");
    sqlx::raw_sql(NESTED_CAP)
        .execute(&pool)
        .await
        .must_with("apply step 0003");
    let refused = PgLedger::open(pool.clone(), setup(fx)).await.must_err();
    assert_eq!(refused, OpenError::MigrationMissing { name: "0004_wallet" });
    assert_eq!(
        crate::pg::migrate(&pool).await.must(),
        vec!["0004_wallet", "0005_day_cap_is_hard", "0006_named_work", "0007_day_refusal", "0008_budget_period", "0009_soft_allocation", "0010_actual_cost_lines", "0011_reserved_purchases", "0012_purchase_overruns", "0013_credit_transfer", "0014_closed_work_hold", "0015_day_admission_and_reset_remaining", "0016_payer_day_shard"]
    );
    assert!(crate::pg::migrate(&pool).await.must().is_empty());
    let (wallets, lines): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM budget.wallet), (SELECT count(*) FROM budget.line)",
    )
    .fetch_one(&pool)
    .await
    .must();
    assert_eq!((wallets, lines), (0, 0), "a new step starts empty");
    drop(PgLedger::open(pool.clone(), setup(fx)).await.must());
    pool.close().await;
    scratch.drop_db().await;

    // A database with no budget tables at all stays what the contract says: a ledger fault, not a missing step.
    let empty = fx.pg().scratch.sibling().await;
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .acquire_timeout(Duration::from_secs(10))
        .connect(&empty.url())
        .await
        .must_with("connect to the empty database");
    let refused = PgLedger::open(pool.clone(), setup(fx)).await.must_err();
    assert!(matches!(refused, OpenError::Ledger(_)), "{refused:?}");
    pool.close().await;
    empty.drop_db().await;
}

/// A database as the build before named work left it, holding money: one settled call and one in flight, under a callback.
pub(super) async fn c99(fx: &Fixture) {
    let (scratch, pool) = at_baseline(fx).await;
    for step in [STARTED_JOBS, NESTED_CAP, WALLET, DAY_CAP] {
        sqlx::raw_sql(step).execute(&pool).await.must_with("apply an older step");
    }
    let core = Arc::new(PgCore {
        pool: pool.clone(),
        policy: suite_policy(),
        clock: fx.clock.clock(),
        permits: Semaphore::new(2),
    });
    let payer = crate::fakes::test_payer();
    crate::pg::declare_payer(&core, AnyPayer::Capped(payer), DayCap::Limited(usd(100_000)))
        .await
        .must();
    let akey = crate::fakes::test_allowance_key();
    let aid = open_allowance_historical(&pool, payer, &akey, usd(50_000).col()).await;
    let old_key = WorkKey::from(Uuid::new_v4());
    let old_meter = core.open_cap(aid, &old_key).await.must();
    let route = Route::Cap(old_meter);
    let attempt = crate::engine::Attempt::new();
    let settled = new_key();
    let reserved = core
        .reserve(settled, hold(100), &route, &attempt, crate::engine::Weighed::AtTheLimit, None)
        .await
        .must();
    assert!(matches!(reserved, crate::engine::Reserve::Admitted(_)));
    core.settle(
        &Ticket {
            paid_ref: PaidRef::new(settled),
        },
        stated(40),
    )
    .await
    .must();
    let in_flight = new_key();
    let attempt = crate::engine::Attempt::new();
    core.reserve(in_flight, hold(100), &route, &attempt, crate::engine::Weighed::AtTheLimit, None)
        .await
        .must();

    // Seed a wallet and a set-aside line from the pre-0010 schema to verify step 0010 leaves existing
    // lines unchanged (amount fixed, actual_cost defaults to false).
    let hist_line_id = Uuid::new_v4();
    let seeded_amount: i64 = 500;
    sqlx::query("INSERT INTO budget.wallet (payer) SELECT payer FROM budget.payer LIMIT 1")
        .execute(&pool)
        .await
        .must_with("seed a historical wallet for the line test");
    sqlx::query(
        "INSERT INTO budget.line (line, payer, seq, unit_id, amount, state, set_aside_at)
         SELECT $1, payer, 1, gen_random_uuid(), $2, 'set_aside', now() FROM budget.wallet LIMIT 1",
    )
    .bind(hist_line_id)
    .bind(seeded_amount)
    .execute(&pool)
    .await
    .must_with("seed a historical line without actual_cost");

    // Named work's steps, alone, on a database with money in it.
    let before = snapshot(&pool).await;
    assert_eq!(
        crate::pg::migrate(&pool).await.must(),
        vec!["0006_named_work", "0007_day_refusal", "0008_budget_period", "0009_soft_allocation", "0010_actual_cost_lines", "0011_reserved_purchases", "0012_purchase_overruns", "0013_credit_transfer", "0014_closed_work_hold", "0015_day_admission_and_reset_remaining", "0016_payer_day_shard"]
    );
    let after = snapshot(&pool).await;
    assert_eq!(after, before, "the step moved a row or a counter");
    // Step 0013 adds both transfer counters at zero to every existing wallet and writes no receipt.
    let (wallets, nonzero): (i64, i64) = sqlx::query_as(
        "SELECT count(*), count(*) FILTER (WHERE transferred_in <> 0 OR transferred_out <> 0) FROM budget.wallet",
    )
    .fetch_one(&pool)
    .await
    .must();
    assert!(wallets > 0, "the historical wallets are still there");
    assert_eq!(nonzero, 0, "every existing wallet starts both transfer counters at zero");
    let receipts: i64 = sqlx::query_scalar("SELECT count(*) FROM budget.credit_transfer")
        .fetch_one(&pool)
        .await
        .must();
    assert_eq!(receipts, 0, "the migration wrote no transfer receipt");
    // Step 0009 adds is_soft = false to every pre-existing allowance; none become soft.
    let soft_allowances: i64 = sqlx::query_scalar("SELECT count(*) FROM budget.allowance WHERE is_soft")
        .fetch_one(&pool)
        .await
        .must();
    assert_eq!(soft_allowances, 0, "all pre-existing allowances remain hard (is_soft = false)");
    // Step 0010 adds actual_cost = false to every pre-existing line; the seeded line's amount is unchanged.
    let (line_amount, line_actual_cost): (i64, bool) =
        sqlx::query_as("SELECT amount, actual_cost FROM budget.line WHERE line = $1")
            .bind(hist_line_id)
            .fetch_one(&pool)
            .await
            .must();
    assert_eq!(line_amount, seeded_amount, "migration did not change the seeded line's amount");
    assert!(!line_actual_cost, "the seeded line defaulted to actual_cost = false");
    // Step 0014 adds nullable closed_work_hold to every pre-existing line; the seeded line's hold is unchanged.
    let (cwh_is_null, hold_amount): (bool, i64) =
        sqlx::query_as("SELECT closed_work_hold IS NULL, budget.line_hold(t) FROM budget.line AS t WHERE line = $1")
            .bind(hist_line_id)
            .fetch_one(&pool)
            .await
            .must();
    assert!(cwh_is_null, "the seeded line's closed_work_hold defaults to NULL");
    assert_eq!(hold_amount, seeded_amount, "budget.line_hold returns the unchanged original amount");
    every_meter_is_a_callbacks(&pool).await;
    assert!(crate::pg::migrate(&pool).await.must().is_empty());

    // An older binary's writes still work, and still make callback rows.
    let older_root = WorkKey::from(Uuid::new_v4());
    sqlx::query(
        "INSERT INTO budget.meter (meter, allowance, state, depth, work_key, opened_at) VALUES ($1, $2, 'open', 0, $3, now())",
    )
    .bind(older_root.meter())
    .bind(aid)
    .bind(older_root.uuid())
    .execute(&pool)
    .await
    .must_with("an older binary's insert");
    every_meter_is_a_callbacks(&pool).await;
    let old_sweep = |meter: Uuid| {
        let pool = pool.clone();
        async move {
            sqlx::query("UPDATE budget.meter SET state = 'sealed', sealed_reason = 'swept', sealed_at = now() WHERE meter = $1")
                .bind(meter)
                .execute(&pool)
                .await
        }
    };
    old_sweep(older_root.meter().uuid()).await.must_with("an older binary's sweep of its own row");

    // A new binary's named work is out of an older sweep's reach, and a new one's limits and owner are fixed.
    let ledger = PgLedger::open(pool.clone(), setup(fx)).await.must();
    let allowance = crate::cap::Allowance::new(ledger.engine(), ledger.hub(), aid);
    let worker = Worker::on(&pool).await;
    let named = WorkKey::from(Uuid::new_v4());
    let work = allowance.work(&named, worker.authority()).await.must();
    let phase_key = WorkKey::from(Uuid::new_v4());
    drop(work.cap(&phase_key, usd(1_000)).await.must());
    let refused = old_sweep(named.meter().uuid()).await.must_err();
    let code = refused.as_database_error().and_then(|e| e.code().map(|c| c.into_owned()));
    assert_eq!(code.as_deref(), Some("23514"), "the table refuses it: {refused}");
    let child = crate::ids::MeterId::of_child(named.meter(), &phase_key).uuid();
    let refused = old_sweep(child).await.must_err();
    assert!(refused.as_database_error().is_some(), "a named child is out of reach too");
    let state: String = sqlx::query_scalar("SELECT state FROM budget.meter WHERE meter = $1")
        .bind(named.meter())
        .fetch_one(&pool)
        .await
        .must();
    assert_eq!(state, "open");

    for (write, target) in [
        ("UPDATE budget.meter SET opened_by = 'callback' WHERE meter = $1", child),
        ("UPDATE budget.meter SET opened_by = 'named' WHERE meter = $1", old_meter.uuid()),
        ("UPDATE budget.meter SET max_micro_usd = 7 WHERE meter = $1", child),
    ] {
        let refused = sqlx::query(write).bind(target).execute(&pool).await;
        assert!(refused.is_err(), "the table must refuse: {write}");
    }
    assert_eq!(
        crate::reads::Sweeps::seal_swept(&*ledger, &old_key).await.must(),
        crate::reads::Applied::Now,
        "the new build still sweeps a callback's work"
    );
    drop(work);
    drop(ledger);
    drop(core);
    pool.close().await;
    scratch.drop_db().await;
}

/// A database as the build before this step left it, holding named work beside a callback's, with one settled call and one in flight.
/// The step adds one empty table, so every column of every row that was there must print the same, `opened_by` included.
pub(super) async fn c106(fx: &Fixture) {
    let (scratch, pool) = at_baseline(fx).await;
    for step in [STARTED_JOBS, NESTED_CAP, WALLET, DAY_CAP, NAMED_WORK] {
        sqlx::raw_sql(step).execute(&pool).await.must_with("apply an older step");
    }
    let core = Arc::new(PgCore {
        pool: pool.clone(),
        policy: suite_policy(),
        clock: fx.clock.clock(),
        permits: Semaphore::new(2),
    });
    let payer = crate::fakes::test_payer();
    crate::pg::declare_payer(&core, AnyPayer::Capped(payer), DayCap::Limited(usd(1_000)))
        .await
        .must();
    let akey = crate::fakes::test_allowance_key();
    let aid = open_allowance_historical(&pool, payer, &akey, usd(50_000).col()).await;
    let worker = Worker::on(&pool).await;
    let authority = worker.authority();
    let root_key = WorkKey::from(Uuid::new_v4());
    let root = core.open_work(aid, &root_key, &authority).await.must();
    let phase_key = WorkKey::from(Uuid::new_v4());
    let phase = core.open_named_cap(root, &phase_key, usd(5_000), &authority).await.must();
    let callback = core.open_cap(aid, &WorkKey::from(Uuid::new_v4())).await.must();
    let route = Route::Cap(phase);
    let settled = new_key();
    let attempt = Attempt::new();
    let reserved = core
        .reserve(settled, hold(100), &route, &attempt, Weighed::AtTheLimit, Some(&authority))
        .await
        .must();
    assert!(matches!(reserved, Reserve::Admitted(_)));
    core.settle(
        &Ticket {
            paid_ref: PaidRef::new(settled),
        },
        stated(40),
    )
    .await
    .must();
    let attempt = Attempt::new();
    let reserved = core
        .reserve(new_key(), hold(100), &route, &attempt, Weighed::AtTheLimit, Some(&authority))
        .await
        .must();
    assert!(matches!(reserved, Reserve::Admitted(_)));

    assert_eq!(
        PgLedger::open(pool.clone(), setup(fx)).await.must_err(),
        OpenError::MigrationMissing {
            name: "0007_day_refusal"
        }
    );
    // c106 starts after 0006, so opened_by already exists and is included verbatim.  Exclude
    // only generation (which 0008 adds with DEFAULT 0); the full comparison checks opened_by.
    let before = snapshot_no_generation(&pool).await;
    for table in ["payer", "payer_day", "allowance", "meter", "reservation"] {
        let held = format!("{table}: ");
        assert!(before.iter().any(|row| row.starts_with(&held)), "real rows of {table}: {before:#?}");
    }
    assert_eq!(crate::pg::migrate(&pool).await.must(), vec!["0007_day_refusal", "0008_budget_period", "0009_soft_allocation", "0010_actual_cost_lines", "0011_reserved_purchases", "0012_purchase_overruns", "0013_credit_transfer", "0014_closed_work_hold", "0015_day_admission_and_reset_remaining", "0016_payer_day_shard"]);
    assert_eq!(snapshot_no_generation(&pool).await, before, "the step moved a row or a column");
    // Step 0009 adds is_soft = false to every pre-existing allowance; none become soft.
    let soft_allowances: i64 = sqlx::query_scalar("SELECT count(*) FROM budget.allowance WHERE is_soft")
        .fetch_one(&pool)
        .await
        .must();
    assert_eq!(soft_allowances, 0, "all pre-existing allowances remain hard (is_soft = false)");
    // Pre-existing payer_day and reservation rows must land at generation 0 (DEFAULT from 0008).
    let (pd_nonzero, res_nonzero): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM budget.payer_day WHERE generation <> 0),
                (SELECT count(*) FROM budget.reservation WHERE generation <> 0)",
    )
    .fetch_one(&pool)
    .await
    .must();
    assert_eq!((pd_nonzero, res_nonzero), (0, 0), "pre-existing rows must land at generation 0");
    assert!(crate::pg::migrate(&pool).await.must().is_empty());

    // Old named work comes back with nothing invented, and its next refusal is saved against what it held before the step.
    let ledger = PgLedger::open(pool.clone(), setup(fx)).await.must();
    let allowance = crate::cap::Allowance::new(ledger.engine(), ledger.hub(), aid);
    let work = allowance.work(&root_key, authority).await.must();
    assert_eq!(work.daily_limit_refusal().await.must(), None, "the step invents no refusal");
    let ran = count();
    let spend = work.spend();
    let refused = match spend.pay(price(2_000), ok_with(CallCost::stated(usd(2_000)), &ran)).await {
        Err(PayError::OutOfMoney(refused)) => refused,
        other => panic!("expected a money refusal, found {other:?}"),
    };
    assert_eq!((refused.settled, refused.unconfirmed), (usd(40), usd(100)));
    assert_eq!(work.daily_limit_refusal().await.must(), Some(refused));

    for meter in [phase, callback] {
        let refused = sqlx::query(
            "INSERT INTO budget.day_refusal
                 (root_meter, day, cap_micro_usd, settled_micro_usd, unconfirmed_micro_usd, asked_micro_usd)
             VALUES ($1, current_date, 0, 0, 0, 0)",
        )
        .bind(meter)
        .execute(&pool)
        .await
        .must_err();
        let code = refused.as_database_error().and_then(|e| e.code().map(|c| c.into_owned()));
        assert_eq!(code.as_deref(), Some("23514"), "only the root of named work holds a row: {refused}");
    }

    drop(spend);
    drop(work);
    drop(ledger);
    drop(core);
    pool.close().await;
    scratch.drop_db().await;
}
