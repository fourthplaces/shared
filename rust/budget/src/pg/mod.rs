//! `budget::pg` (feature `pg`): the Postgres ledger. The only place sqlx is named.

mod admin_impl;
mod amount;
mod caps;
mod codes;
mod engine;
mod fault;
mod reads;
mod sweeps;
#[cfg(feature = "fakes")]
pub mod testkit;
mod wallet;

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::pool::PoolConnection;
use sqlx::Postgres;
use tokio::sync::Semaphore;
use tracing::Instrument;

use crate::cap::{Allowance, CapLedger};
use crate::config::{Backoff, CancelCheck, Clock, LedgerPolicy, Pending, Setup};
use crate::engine::{Engine, Route};
use crate::errors::{
    corrupt, AllowanceError, CapConflict, LedgerFault, OpenError, SetupError, Table,
};
use crate::hub::Hub;
use crate::ids::{AllowanceKey, AnyPayer, DayCap, Payer};
use crate::span::Span;
use crate::spend::{Admit, Spend};
use crate::usd::Usd;

pub use reads::Reader;
pub use sqlx::PgPool;

use codes::{CapKind, UseKind};
use fault::fault_of;

/// One step of budget's tables. `makes` is a relation or a function the step creates, spelled as Postgres reads it (`schema.name`; a
/// function by its bare name, so no two functions of budget share one): the SQL is plain `CREATE` and not safe to run twice, and budget
/// keeps no record of what ran, so Postgres is asked whether that object is there. A step that only replaces a function makes nothing
/// the question can see, so it creates a new one (0003's `budget.meter_verdict`) for the question to find.
struct Migration {
    name: &'static str,
    makes: &'static str,
    sql: &'static str,
}

impl Migration {
    const fn new(name: &'static str, makes: &'static str, sql: &'static str) -> Migration {
        Migration { name, makes, sql }
    }
}

/// Every step budget ships, in order. Private: the one way to apply them is [`migrate`], so no caller keeps a list of its own.
const MIGRATIONS: &[Migration] = &[
    Migration::new(
        "0001_baseline",
        "budget.payer",
        include_str!("../../migrations/0001_baseline.sql"),
    ),
    // A composite type has a `pg_class` row, so `to_regclass` finds it.
    Migration::new(
        "0002_started_jobs",
        "budget.verdict",
        include_str!("../../migrations/0002_started_jobs.sql"),
    ),
    // A function is in `pg_proc`, not `pg_class`, so `has_run` looks for it with `to_regproc`.
    Migration::new(
        "0003_nested_cap_is_hard",
        "budget.meter_verdict",
        include_str!("../../migrations/0003_nested_cap_is_hard.sql"),
    ),
    // A table has a `pg_class` row, so `to_regclass` finds it.
    Migration::new(
        "0004_wallet",
        "budget.wallet",
        include_str!("../../migrations/0004_wallet.sql"),
    ),
    Migration::new(
        "0005_day_cap_is_hard",
        "budget.day_verdict",
        include_str!("../../migrations/0005_day_cap_is_hard.sql"),
    ),
    // A column cannot be asked for, so `has_run` looks for the guard this step creates beside it.
    Migration::new(
        "0006_named_work",
        "budget.guard_meter_lifecycle",
        include_str!("../../migrations/0006_named_work.sql"),
    ),
    Migration::new(
        "0007_day_refusal",
        "budget.day_refusal",
        include_str!("../../migrations/0007_day_refusal.sql"),
    ),
    // `reset_budget_period` is a new function: `to_regproc` finds it.
    Migration::new(
        "0008_budget_period",
        "budget.reset_budget_period",
        include_str!("../../migrations/0008_budget_period.sql"),
    ),
    // A guard trigger has a `pg_proc` row, so `to_regproc` finds it.
    Migration::new(
        "0009_soft_allocation",
        "budget.guard_allowance_mode",
        include_str!("../../migrations/0009_soft_allocation.sql"),
    ),
    // `guard_actual_cost_line` is a new trigger function: `to_regproc` finds it.
    Migration::new(
        "0010_actual_cost_lines",
        "budget.guard_actual_cost_line",
        include_str!("../../migrations/0010_actual_cost_lines.sql"),
    ),
    Migration::new(
        "0011_reserved_purchases",
        "budget.outstanding_purchases",
        include_str!("../../migrations/0011_reserved_purchases.sql"),
    ),
    Migration::new(
        "0012_purchase_overruns",
        "budget.is_hold_kind",
        include_str!("../../migrations/0012_purchase_overruns.sql"),
    ),
    // A table has a `pg_class` row, so `to_regclass` finds it.
    Migration::new(
        "0013_credit_transfer",
        "budget.credit_transfer",
        include_str!("../../migrations/0013_credit_transfer.sql"),
    ),
    // `line_hold` is a new function: `to_regproc` finds it.
    Migration::new(
        "0014_closed_work_hold",
        "budget.line_hold",
        include_str!("../../migrations/0014_closed_work_hold.sql"),
    ),
    // `day_admission` is a new function: `to_regproc` finds it.
    Migration::new(
        "0015_day_admission_and_reset_remaining",
        "budget.day_admission",
        include_str!("../../migrations/0015_day_admission_and_reset_remaining.sql"),
    ),
    // A table has a `pg_class` row, so `to_regclass` finds it.
    Migration::new(
        "0016_payer_day_shard",
        "budget.payer_day_shard",
        include_str!("../../migrations/0016_payer_day_shard.sql"),
    ),
];

/// The app's answer to "does this worker still own this work?", asked inside the transaction that would spend or
/// close. budget knows nothing else about it. It must read through `tx` and take any lock it needs there, so that the
/// answer holds until budget commits, and the source of truth must therefore live in this same database. It runs
/// before budget takes any money lock.
///
/// One value stands for one worker for its whole life. It must never come to mean a replacement: every clone of an
/// `Authority`, including those an old worker still holds, keeps asking about the worker it was made for.
#[async_trait]
pub trait PurchaseAuthority: Send + Sync + 'static {
    async fn check_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> Result<(), crate::errors::AuthorityFailed>;
}

/// The handle `Allowance::work` takes, around the app's check.
pub fn authority(check: Arc<dyn PurchaseAuthority>) -> crate::authority::Authority {
    crate::authority::Authority(crate::authority::Kind::Postgres(check))
}

/// Budget's tables could not be brought up. Nothing was kept: every step runs in one transaction.
///
/// `source()` is the ledger's own classification of the failure (`LedgerFault`: a lost connection or a lock timeout is `Unavailable`
/// or `Busy`, a role that may not create is `NotPermitted`); the text says what was being done and what the database said.
#[derive(Debug, thiserror::Error)]
#[error("budget's tables could not be brought up: {words}")]
pub struct MigrateFailed {
    #[source]
    fault: LedgerFault,
    words: String,
}

impl MigrateFailed {
    fn new(e: sqlx::Error, doing: impl fmt::Display) -> MigrateFailed {
        let words = format!("{e}, while {doing}");
        MigrateFailed {
            fault: fault_of(e, Table::Schema),
            words,
        }
    }
}

/// Whether a step has been applied to this database: the relation or function it makes is there. The one place that question is asked, so
/// `migrate` (skip what ran) and `PgLedger::open` (refuse what did not) cannot disagree about it.
async fn has_run<'e>(
    db: impl sqlx::PgExecutor<'e>,
    step: &Migration,
) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT to_regclass($1) IS NOT NULL OR to_regproc($1) IS NOT NULL")
        .bind(step.makes)
        .fetch_one(db)
        .await
}

/// The text a step runs, through a function that takes the step as a parameter: organ-check OC-6 reads `step.sql` only as a field of a
/// parameter whose type has a table of values in this crate ([`MIGRATIONS`]), and a loop variable has no type it can read.
fn sql_of(step: &Migration) -> &'static str {
    step.sql
}

/// Brings budget's tables up: one transaction under an advisory lock named `budget.migrate`, each step run only when the relation or function it
/// makes is missing, so it is safe on every start and from any number of processes at once, and a step that fails leaves none of them half made.
/// Returns the names of the steps it ran; empty means the tables were already current.
///
/// `.await` it from startup code: the files run through `raw_sql` inside a transaction, and rustc cannot prove that future `Send`, so it
/// cannot be handed to `tokio::spawn` (the limit jotpad's and memo's `migrate` document).
pub async fn migrate(pool: &PgPool) -> Result<Vec<&'static str>, MigrateFailed> {
    let mut tx = pool
        .begin()
        .await
        .map_err(|e| MigrateFailed::new(e, "opening its transaction"))?;
    sqlx::query("SELECT pg_advisory_xact_lock(hashtext($1))")
        .bind("budget.migrate")
        .execute(&mut *tx)
        .await
        .map_err(|e| MigrateFailed::new(e, "taking its lock"))?;
    let mut ran = Vec::new();
    for step in MIGRATIONS {
        let there = has_run(&mut *tx, step).await.map_err(|e| {
            MigrateFailed::new(e, format_args!("asking whether {} already ran", step.name))
        })?;
        if there {
            continue;
        }
        sqlx::raw_sql(sql_of(step))
            .execute(&mut *tx)
            .await
            .map_err(|e| MigrateFailed::new(e, format_args!("running {}", step.name)))?;
        ran.push(step.name);
    }
    tx.commit()
        .await
        .map_err(|e| MigrateFailed::new(e, "committing"))?;
    Ok(ran)
}

/// The engine of a Postgres ledger: every method is one autocommit function call.
pub(crate) struct PgCore {
    pub(crate) pool: PgPool,
    pub(crate) policy: LedgerPolicy,
    pub(crate) clock: Clock,
    /// Settles and voids share one permit pool, smaller than the connection pool, so they can
    /// never starve a reserve.
    pub(crate) permits: Semaphore,
}

/// Milliseconds since `t0` on the injected clock (a clock that stands still reads 0).
pub(crate) fn since_ms(clock: &Clock, t0: DateTime<Utc>) -> i64 {
    (clock.now() - t0).num_milliseconds()
}

/// A pool acquire is its own span: pool waits are a measured stall (P03). When no clock is
/// attached (timeless read-only adapter), `waited_ms` stays unset rather than recording a fake 0.
pub(crate) async fn acquire_pool(
    pool: &PgPool,
    clock: Option<&Clock>,
) -> Result<PoolConnection<Postgres>, LedgerFault> {
    let span = tracing::info_span!(
        Span::PoolAcquire.name(),
        waited_ms = tracing::field::Empty,
        pool_size = pool.size(),
        idle = pool.num_idle()
    );
    let t0 = clock.map(Clock::now);
    let r = pool.acquire().instrument(span.clone()).await;
    if let (Some(clock), Some(t0)) = (clock, t0) {
        span.record("waited_ms", since_ms(clock, t0));
    }
    r.map_err(|e| fault_of(e, Table::Reservation))
}

impl PgCore {
    /// A pool acquire is its own span: pool waits are a measured stall (P03).
    pub(crate) async fn acquire(&self) -> Result<PoolConnection<Postgres>, LedgerFault> {
        acquire_pool(&self.pool, Some(&self.clock)).await
    }

    pub(crate) fn lock_timeout_ms(&self) -> i32 {
        i32::try_from(self.policy.reserve_lock_timeout_ms.get()).unwrap_or(i32::MAX)
    }

    pub(crate) fn settle_lock_ms(&self) -> i32 {
        i32::try_from(self.policy.settle_lock_timeout_ms.get()).unwrap_or(i32::MAX)
    }
}

pub struct PgLedger {
    pub(crate) core: Arc<PgCore>,
    pub(crate) hub: Arc<Hub>,
}

impl fmt::Debug for PgLedger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PgLedger(..)")
    }
}

impl PgLedger {
    /// Once per process, after [`migrate`] has brought budget's tables up. A database with no budget tables is a `LedgerFault`; one with
    /// some but not every step is `OpenError::MigrationMissing`, naming the first step it lacks, and nothing is written. Declares the
    /// payers (idempotent: the same cap is Ok; a different cap is `OpenError::CapConflict`, nothing
    /// written; raising a cap is `Admin::set_day_cap`). Starts the outbox on a thread and runtime
    /// the ledger owns. An `Arc`, because every `Spend` holds it.
    pub async fn open(pool: PgPool, setup: Setup<'_>) -> Result<Arc<PgLedger>, OpenError> {
        let settle = setup.policy.settle_concurrency.get();
        let max = pool.options().get_max_connections();
        if settle >= max {
            return Err(OpenError::SettleNotBelowPool { settle, pool: max });
        }
        let (initial, retry_max) = (
            setup.policy.retry_initial_ms.get(),
            setup.policy.retry_max_ms.get(),
        );
        if initial > retry_max {
            return Err(OpenError::RetryBackwards {
                initial,
                max: retry_max,
            });
        }
        let hub = Hub::start(
            Backoff::of(&setup.policy),
            Duration::from_millis(u64::from(setup.policy.seal_wait_ms.get())),
            Usd::from_knob(setup.policy.room_overshoot_micro_usd),
            setup.clock.clone(),
        )
        .map_err(|_cause| OpenError::OutboxStart)?;
        let core = Arc::new(PgCore {
            pool,
            policy: setup.policy,
            clock: setup.clock,
            permits: Semaphore::new(usize::try_from(settle).unwrap_or(usize::MAX)),
        });
        // A missing schema is a fault HERE, also with no payer to declare: it must not wait for the
        // first spend to find out.
        sqlx::query("SELECT 1 FROM budget.payer LIMIT 0")
            .execute(&core.pool)
            .await
            .map_err(|e| fault_of(e, Table::Payer))?;
        // The tables are there, but are they this build's? A binary newer than its database would fail at its first paid call, mid-run
        // (Postgres 42883, `budget.reserve` with ten arguments does not exist), and `fault_of` files that as `LedgerFault::Bug`.
        for step in MIGRATIONS {
            if !has_run(&core.pool, step)
                .await
                .map_err(|e| fault_of(e, Table::Schema))?
            {
                return Err(OpenError::MigrationMissing { name: step.name });
            }
        }
        for (payer, cap) in setup.payers {
            declare_payer(&core, *payer, *cap).await?;
        }
        Ok(Arc::new(PgLedger { core, hub }))
    }

    /// Spent from directly, bounded by the day cap alone (sign-in SMS). There is no cap route
    /// here: a capped payer is spent only through an allowance.
    pub fn ambient(&self, p: crate::ids::AmbientPayer, c: CancelCheck) -> Spend {
        Spend::new(
            self.core.clone(),
            Route::Ambient(p),
            c,
            self.hub.clone(),
            Vec::new(),
            Admit::Plain,
        )
    }

    /// The most a call inside a started job (`Spend::with_room`) may pass its allowance's limit by: the number this ledger was opened with
    /// (`LedgerPolicy::room_overshoot_micro_usd`), read back and never recomputed. A program that must say the worst case of work it starts reads it here, so the number is
    /// stated once, in the policy, and no second copy can drift from it. It is a fact about the ledger and moves for nobody: nothing changes it after `open`.
    pub fn overshoot(&self) -> Usd {
        self.hub.overshoot()
    }

    /// Waits until NO paid call that began before this observation is in flight AND every
    /// submitted settle, void and seal is answered, or `within` elapses: call before a graceful
    /// exit.
    pub async fn flush(&self, within: Duration) -> Result<(), Pending> {
        self.hub.flush(within).await
    }

    /// The engine behind this ledger, for the contract suite.
    #[cfg(feature = "contract-suite")]
    pub(crate) fn engine(&self) -> Arc<dyn Engine> {
        self.core.clone()
    }

    #[cfg(feature = "contract-suite")]
    pub(crate) fn hub(&self) -> Arc<Hub> {
        self.hub.clone()
    }

    #[cfg(feature = "contract-suite")]
    pub(crate) fn core(&self) -> Arc<PgCore> {
        self.core.clone()
    }
}

#[async_trait]
impl CapLedger for PgLedger {
    async fn allowance(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        cap: Usd,
    ) -> Result<Allowance, AllowanceError> {
        let engine: Arc<dyn Engine> = self.core.clone();
        let id = engine.open_allowance(payer, key, cap).await?;
        Ok(Allowance::new(engine, self.hub.clone(), id))
    }

    async fn allocation(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
    ) -> Result<Allowance, AllowanceError> {
        let engine: Arc<dyn Engine> = self.core.clone();
        let id = engine.open_allocation(payer, key, amount).await?;
        Ok(Allowance::new(engine, self.hub.clone(), id))
    }
}

fn cap_cols(cap: DayCap) -> (&'static str, Option<i64>) {
    match cap {
        DayCap::Limited(u) => (CapKind::Limited.as_col(), Some(u.col())),
        DayCap::Unmetered => (CapKind::Unmetered.as_col(), None),
    }
}

fn cap_of(kind: &str, micro: Option<i64>) -> Option<DayCap> {
    match (CapKind::from_col(kind), micro) {
        (Some(CapKind::Limited), Some(n)) => Usd::from_col(n).map(DayCap::Limited),
        (Some(CapKind::Unmetered), None) => Some(DayCap::Unmetered),
        _ => None,
    }
}

/// Why a payer declaration did not land. Declaring does no policy check, so unlike `OpenError` it
/// has no policy arm: each caller widens it into the error type its own verb returns.
#[derive(Debug)]
pub(crate) enum DeclareError {
    CapConflict(CapConflict),
    Ledger(LedgerFault),
}

impl From<LedgerFault> for DeclareError {
    fn from(f: LedgerFault) -> Self {
        DeclareError::Ledger(f)
    }
}

impl From<DeclareError> for OpenError {
    fn from(e: DeclareError) -> Self {
        match e {
            DeclareError::CapConflict(c) => OpenError::CapConflict(c),
            DeclareError::Ledger(f) => OpenError::Ledger(f),
        }
    }
}

impl From<DeclareError> for SetupError {
    fn from(e: DeclareError) -> Self {
        match e {
            DeclareError::CapConflict(c) => SetupError::CapConflict(c),
            DeclareError::Ledger(f) => SetupError::Ledger(f),
        }
    }
}

/// One autocommit statement per payer: insert it, or on a replay compare the day cap. Returns
/// whether this call inserted it.
pub(crate) async fn declare_payer(
    core: &PgCore,
    p: AnyPayer,
    cap: DayCap,
) -> Result<bool, DeclareError> {
    let span = tracing::info_span!(
        Span::CreatePayer.name(),
        wait_pool_ms = tracing::field::Empty,
        exec_ms = tracing::field::Empty
    );
    async {
        let (kind, micro) = cap_cols(cap);
        let use_kind = match p {
            AnyPayer::Capped(_) => UseKind::Metered.as_col(),
            AnyPayer::Ambient(_) => UseKind::Ambient.as_col(),
        };
        let t0 = core.clock.now();
        let mut conn = core.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&core.clock, t0));
        let t1 = core.clock.now();
        let inserted: Option<(uuid::Uuid,)> = sqlx::query_as(
            "INSERT INTO budget.payer (payer, day_cap_kind, day_cap_micro_usd, use_kind, set_at)
             VALUES ($1, $2, $3, $4, $5) ON CONFLICT (payer) DO NOTHING RETURNING payer",
        )
        .bind(p.uuid())
        .bind(kind)
        .bind(micro)
        .bind(use_kind)
        .bind(core.clock.now())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| fault_of(e, Table::Payer))?;
        if inserted.is_some() {
            tracing::Span::current().record("exec_ms", since_ms(&core.clock, t1));
            return Ok(true);
        }
        // The conflicting row may have committed while the insert waited, so it is read by a
        // second statement (a fresh snapshot) and compared, never assumed to be ours.
        let row: Option<(String, Option<i64>)> = sqlx::query_as(
            "SELECT day_cap_kind, day_cap_micro_usd FROM budget.payer WHERE payer = $1",
        )
        .bind(p.uuid())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| fault_of(e, Table::Payer))?;
        tracing::Span::current().record("exec_ms", since_ms(&core.clock, t1));
        let Some((k, m)) = row else {
            return Err(DeclareError::Ledger(corrupt(Table::Payer)));
        };
        let existing = cap_of(&k, m).ok_or(corrupt(Table::Payer))?;
        if existing != cap {
            return Err(DeclareError::CapConflict(CapConflict {
                payer: p,
                existing,
                asked: cap,
            }));
        }
        Ok(false)
    }
    .instrument(span)
    .await
}

/// The classification of an sqlx error as the suite needs to show it (C57).
#[cfg(feature = "contract-suite")]
pub(crate) fn fault_for_suite(e: sqlx::Error) -> LedgerFault {
    fault_of(e, Table::Reservation)
}
