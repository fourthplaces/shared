//! C93 to C98: named work, which outlives the worker that opened it. C100 to C105: the daily-limit refusal it keeps. C99 and
//! C106, the upgrades, are in `migration`.
//!
//! The fake's ownership is a test's switch under its state's mutex, and Postgres's is a real row of this suite's own, read
//! in budget's transaction. Each check runs on both unless it is about what only row locks can show.

use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::authority::Authority;
use crate::cap::{Allowance, CapLedger, Spent};
use crate::config::CancelCheck;
use crate::cost::{Billed, CallCost};
use crate::engine::{Attempt, Engine, Reserve, Route, Weighed};
use crate::errors::{
    AuthorityFailed, CapError, Exhausted, LedgerFault, LifecycleError, Limit, NestError, PayError,
    StartFailed, Stopped, WorkError,
};
use crate::fakes::{AuthorityControl, FakeLedger, Op, Script};
use crate::ids::{AllowanceKey, DayCap, Payer, SealReason, WorkKey};
use crate::pg::{PgCore, PgLedger, PurchaseAuthority};
use crate::reads::{Abandon, Charge, Page, Scope, Sum};
use crate::spend::Spend;
use crate::usd::Usd;

use super::fixture::{Fixture, Kind};
use super::kit::*;

type Bought = Result<Billed<R>, PayError<F>>;

const OWNER_TABLE: &str =
    "CREATE TABLE IF NOT EXISTS contract_owner (work uuid PRIMARY KEY, token uuid NOT NULL)";

/// One worker's claim on a row. The lock is held until budget commits.
struct OwnerRow {
    work: Uuid,
    token: Uuid,
    broken: Arc<AtomicBool>,
}

#[async_trait]
impl PurchaseAuthority for OwnerRow {
    async fn check_in(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(), AuthorityFailed> {
        let read = if self.broken.load(Ordering::SeqCst) {
            "SELECT token FROM contract_owner_is_not_here WHERE work = $1"
        } else {
            "SELECT token FROM contract_owner WHERE work = $1 FOR UPDATE"
        };
        let current: Result<Option<Uuid>, sqlx::Error> = sqlx::query_scalar(read)
            .bind(self.work)
            .fetch_optional(&mut **tx)
            .await;
        match current {
            Ok(Some(token)) if token == self.token => Ok(()),
            Ok(_) => Err(AuthorityFailed::Lost),
            Err(why) => Err(AuthorityFailed::CheckFailed {
                reason: why.to_string(),
            }),
        }
    }
}

enum Ownership {
    Fake(AuthorityControl),
    Row {
        pool: PgPool,
        work: Uuid,
        broken: Arc<AtomicBool>,
    },
}

/// A worker, and the means of ending its right to act.
pub(super) struct Worker {
    authority: Authority,
    ownership: Ownership,
}

impl Worker {
    async fn of(fx: &Fixture) -> Worker {
        match fx.kind() {
            Kind::Fake => {
                let (authority, control) = fx.fake().authority();
                Worker {
                    authority,
                    ownership: Ownership::Fake(control),
                }
            }
            Kind::Pg => Worker::on(&fx.pg().pool).await,
        }
    }

    pub(super) async fn on(pool: &PgPool) -> Worker {
        sqlx::query(OWNER_TABLE)
            .execute(pool)
            .await
            .must_with("make the owner table");
        let (work, token, broken) = (
            Uuid::new_v4(),
            Uuid::new_v4(),
            Arc::new(AtomicBool::new(false)),
        );
        sqlx::query("INSERT INTO contract_owner (work, token) VALUES ($1, $2)")
            .bind(work)
            .bind(token)
            .execute(pool)
            .await
            .must_with("record the owner");
        let check = OwnerRow {
            work,
            token,
            broken: broken.clone(),
        };
        Worker {
            authority: crate::pg::authority(Arc::new(check)),
            ownership: Ownership::Row {
                pool: pool.clone(),
                work,
                broken,
            },
        }
    }

    pub(super) fn authority(&self) -> Authority {
        self.authority.clone()
    }

    /// Another worker takes the work over.
    async fn lose(&self) {
        match &self.ownership {
            Ownership::Fake(control) => control.lose(),
            Ownership::Row { pool, work, .. } => {
                sqlx::query("UPDATE contract_owner SET token = gen_random_uuid() WHERE work = $1")
                    .bind(work)
                    .execute(pool)
                    .await
                    .must_with("take the work over");
            }
        }
    }

    /// From now on this worker's check cannot answer.
    fn break_check(&self) {
        match &self.ownership {
            Ownership::Fake(control) => control.fail("the owner store did not answer"),
            Ownership::Row { broken, .. } => broken.store(true, Ordering::SeqCst),
        }
    }

    /// The owner row, for a check that takes it over in a transaction of its own.
    fn row(&self) -> Uuid {
        match &self.ownership {
            Ownership::Row { work, .. } => *work,
            Ownership::Fake(_) => panic!("only Postgres has an owner row"),
        }
    }
}

fn key() -> WorkKey {
    WorkKey::from(Uuid::new_v4())
}

async fn money(fx: &Fixture, cap: Usd) -> (Allowance, Payer, AllowanceKey) {
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let akey = crate::fakes::test_allowance_key();
    (fx.allowance(payer, &akey, cap).await.must(), payer, akey)
}

async fn buy(spend: &Spend, held: i64, cost: CallCost, ran: &Arc<AtomicUsize>) -> Bought {
    spend.pay(price(held), ok_with(cost, ran)).await
}

async fn buy_stated(spend: &Spend, micro: i64, ran: &Arc<AtomicUsize>) -> Bought {
    buy(spend, micro, CallCost::stated(usd(micro)), ran).await
}

fn out_of_room(bought: &Bought, cap: i64) -> bool {
    matches!(bought, Err(PayError::OutOfMoney(e)) if e.limit == Limit::Meter && e.cap == usd(cap))
}

fn refused_as_lost(bought: &Bought) -> bool {
    matches!(
        bought,
        Err(PayError::Stopped(Stopped::Authority(AuthorityFailed::Lost)))
    )
}

fn refused_unchecked(bought: &Bought) -> bool {
    matches!(
        bought,
        Err(PayError::Stopped(Stopped::Authority(
            AuthorityFailed::CheckFailed { .. }
        )))
    )
}

fn sealed(bought: &Bought) -> bool {
    matches!(
        bought,
        Err(PayError::Stopped(Stopped::Sealed {
            reason: SealReason::Finished
        }))
    )
}

async fn sum_of_work(fx: &Fixture, key: WorkKey) -> Sum {
    fx.flush().await;
    fx.ledger.spend(Scope::Cap(key)).await.must().sum()
}

fn is_final(sum: &Sum, micro: i64) -> bool {
    matches!(sum, Sum::Final { total, .. } if *total == usd(micro))
}

// ---- C93 ---------------------------------------------------------------------------------------

pub(super) async fn c93(fx: &Fixture) {
    let ran = count();
    let (allowance, payer, _) = money(fx, usd(10_000)).await;
    let (work_key, phase_key) = (key(), key());
    let worker = Worker::of(fx).await;
    let first = Arc::new(allowance.work(&work_key, worker.authority()).await.must());
    let again = Arc::new(allowance.work(&work_key, worker.authority()).await.must());

    let phase = first.cap(&phase_key, usd(1_000)).await.must();
    let first_fit = buy_stated(&phase.spend(), 600, &ran).await.must().paid_ref.id();
    let same = again.cap(&phase_key, usd(1_000)).await.must();
    fx.flush().await;
    assert!(
        out_of_room(&buy_stated(&same.spend(), 500, &ran).await, 1_000),
        "the counters came back with the scope"
    );
    let second_fit = buy_stated(&same.spend(), 400, &ran).await.must().paid_ref.id();
    assert!(
        is_final(&sum_of_work(fx, work_key).await, 1_000),
        "both handles are one scope"
    );

    assert_eq!(
        again.cap(&phase_key, usd(2_000)).await.must_err(),
        WorkError::NumbersChanged {
            existing: usd(1_000),
            asked: usd(2_000)
        },
        "the first amount stands, and no grant came from asking again"
    );
    let other = fx
        .allowance(payer, &crate::fakes::test_allowance_key(), usd(10_000))
        .await
        .must();
    assert_eq!(
        other.work(&work_key, worker.authority()).await.must_err(),
        WorkError::OtherOwner
    );

    // One key under two parents is two scopes, and the second has all its room.
    let second_parent = again.cap(&key(), usd(5_000)).await.must();
    let second = second_parent.cap(&phase_key, usd(1_000)).await.must();
    let sibling = buy_stated(&second.spend(), 1_000, &ran).await.must().paid_ref.id();

    // Two recoveries at once: one row, and each handle meets the other's spending.
    let racing = key();
    let recover = |work: &Arc<crate::cap::Work>| {
        let work = work.clone();
        tokio::spawn(async move { work.cap(&racing, usd(100)).await })
    };
    let (a, b) = (recover(&first), recover(&again));
    let (a, b) = (a.await.must().must(), b.await.must().must());
    assert!(a.reservation_ids().await.must().is_empty());
    assert_eq!(fx.ledger.work_reservations(work_key, &[key()]).await.must(), None);
    let paid = buy_stated(&a.spend(), 100, &ran).await.must().paid_ref.id();
    fx.flush().await;
    assert!(out_of_room(&buy_stated(&b.spend(), 1, &ran).await, 100));

    assert_eq!(
        phase.cap(&key(), usd(1_001)).await.must_err(),
        WorkError::ExceedsParent {
            parent: usd(1_000),
            asked: usd(1_001)
        }
    );
    let phase_rows = same.reservation_ids().await.must();
    assert_eq!(phase_rows.len(), 2);
    assert!(phase_rows.contains(&first_fit) && phase_rows.contains(&second_fit));
    assert_eq!(fx.ledger.work_reservations(work_key, &[phase_key]).await.must(), Some(phase_rows));
    assert_eq!(second_parent.reservation_ids().await.must(), vec![sibling]);
    assert_eq!(b.reservation_ids().await.must(), vec![paid]);
    let root_rows = first.reservation_ids().await.must();
    assert_eq!(root_rows.len(), 4);
    assert!([first_fit, second_fit, sibling, paid].iter().all(|id| root_rows.contains(id)));

    let second_level = phase.cap(&key(), usd(10)).await.must();
    let third_level = second_level.cap(&key(), usd(10)).await.must();
    assert_eq!(
        third_level.cap(&key(), usd(1)).await.must_err(),
        WorkError::TooDeep
    );
}

// ---- C94 ---------------------------------------------------------------------------------------

/// The same allowance through a new pool and a new ledger on Postgres, which is what a restarted process has.
async fn reconnected(
    fx: &Fixture,
    payer: Payer,
    akey: &AllowanceKey,
    cap: Usd,
) -> (Allowance, Option<PgPool>) {
    if fx.kind() == Kind::Fake {
        return (fx.allowance(payer, akey, cap).await.must(), None);
    }
    // More connections than the suite policy's settle permits, which `PgLedger::open` requires.
    let pool = PgPoolOptions::new()
        .max_connections(8)
        .connect(&fx.pg().scratch.url())
        .await
        .must_with("a second pool");
    let setup = crate::config::Setup {
        policy: super::fixture::suite_policy(),
        clock: fx.clock.clock(),
        payers: &[],
    };
    let ledger = PgLedger::open(pool.clone(), setup).await.must();
    (ledger.allowance(payer, akey, cap).await.must(), Some(pool))
}

pub(super) async fn c94(fx: &Fixture) {
    let ran = count();
    let (allowance, payer, akey) = money(fx, usd(10_000)).await;
    let (work_key, phase_key) = (key(), key());
    let phase_limit = usd(1_000);
    let first_worker = Worker::of(fx).await;
    let work = allowance
        .work(&work_key, first_worker.authority())
        .await
        .must();
    let phase = work.cap(&phase_key, phase_limit).await.must();
    buy_stated(&phase.spend(), 400, &ran).await.must();
    // An unknown cost stays counted at its hold, so it takes room as a stated one does.
    buy(&phase.spend(), 200, CallCost::unknown(), &ran)
        .await
        .must();
    fx.flush().await;
    first_worker.lose().await;

    let next_worker = Worker::of(fx).await;
    let (again, pool) = reconnected(fx, payer, &akey, usd(10_000)).await;
    let work = again.work(&work_key, next_worker.authority()).await.must();
    let phase = work.cap(&phase_key, phase_limit).await.must();
    let called = seen(&ran);
    let refused = buy_stated(&phase.spend(), 500, &ran).await;
    assert!(
        out_of_room(&refused, 1_000),
        "60 of 100 is gone, though the allowance has room: {refused:?}"
    );
    assert_eq!(seen(&ran), called, "a refused purchase calls nobody");
    buy_stated(&phase.spend(), 400, &ran).await.must();
    assert!(
        out_of_room(&buy_stated(&phase.spend(), 1, &ran).await, 1_000),
        "and 40 was all there was"
    );
    if let Some(pool) = pool {
        pool.close().await;
    }
}

// ---- C95 ---------------------------------------------------------------------------------------

/// A check that must never run: the ledger it reached cannot have asked for it.
struct NeverAsked;

#[async_trait]
impl PurchaseAuthority for NeverAsked {
    async fn check_in(&self, _tx: &mut Transaction<'_, Postgres>) -> Result<(), AuthorityFailed> {
        panic!("a fake ledger ran a Postgres check")
    }
}

pub(super) async fn c95(fx: &Fixture) {
    let ran = count();
    let (allowance, ..) = money(fx, usd(10_000)).await;
    let work_key = key();

    // Lost: every way of holding the Spend stops, before any provider.
    let worker = Worker::of(fx).await;
    let work = allowance.work(&work_key, worker.authority()).await.must();
    let phase = work.cap(&key(), usd(1_000)).await.must();
    let spend = phase.spend();
    let (switched, _off) = spend.cancellable();
    let copy = spend.clone();
    let inner = spend
        .with_cap(usd(100), async |sub| {
            worker.lose().await;
            buy_stated(&sub, 1, &ran).await
        })
        .await
        .must();
    assert!(
        refused_as_lost(&inner.value),
        "a callback cap's Spend keeps its worker: {:?}",
        inner.value
    );
    assert!(refused_as_lost(&buy_stated(&spend, 1, &ran).await));
    assert!(
        refused_as_lost(&buy_stated(&copy, 1, &ran).await),
        "a clone keeps its worker"
    );
    assert!(
        refused_as_lost(&buy_stated(&switched, 1, &ran).await),
        "a derived Spend keeps its worker"
    );
    let started = spend
        .with_room(hold(1), {
            let ran = ran.clone();
            move |job| async move { refused_as_lost(&buy_stated(&job, 1, &ran).await) }
        })
        .await
        .must();
    assert!(
        started,
        "a job's Spend keeps its worker, though the start check is local"
    );
    assert_eq!(seen(&ran), 0, "no provider ran");
    assert!(
        matches!(
            spend.with_cap(usd(1), async |_sub| ()).await,
            Err(NestError::Authority(AuthorityFailed::Lost))
        ),
        "a lost worker opens no callback cap"
    );
    assert_eq!(
        phase.cap(&key(), usd(1)).await.must_err(),
        WorkError::Authority(AuthorityFailed::Lost)
    );
    assert_eq!(
        phase.close().await.must_err(),
        WorkError::Authority(AuthorityFailed::Lost)
    );
    assert_eq!(
        allowance
            .work(&work_key, worker.authority())
            .await
            .must_err(),
        WorkError::Authority(AuthorityFailed::Lost)
    );
    assert!(
        is_final(&sum_of_work(fx, work_key).await, 0),
        "a refusal leaves no row"
    );

    // A check that cannot answer is that, and never a lost owner or a lack of money.
    let worker = Worker::of(fx).await;
    let work_key = key();
    let work = allowance.work(&work_key, worker.authority()).await.must();
    let spend = work.spend();
    worker.break_check();
    assert!(refused_unchecked(&buy_stated(&spend, 1, &ran).await));
    assert_eq!(seen(&ran), 0, "no provider ran");
    assert!(matches!(
        spend.with_cap(usd(1), async |_sub| ()).await,
        Err(NestError::Authority(AuthorityFailed::CheckFailed { .. }))
    ));
    let failure = work.cap(&key(), usd(1)).await.must_err();
    let WorkError::Authority(AuthorityFailed::CheckFailed { reason }) = failure else {
        panic!("{failure:?}");
    };
    assert!(!reason.is_empty(), "the check's own words are kept");
    assert!(matches!(
        work.close().await,
        Err(WorkError::Authority(AuthorityFailed::CheckFailed { .. }))
    ));

    // An authority from anywhere else is refused, and nothing asks it.
    let foreign = match fx.kind() {
        Kind::Fake => crate::pg::authority(Arc::new(NeverAsked)),
        Kind::Pg => FakeLedger::open().authority().0,
    };
    assert!(matches!(
        allowance.work(&key(), foreign).await,
        Err(WorkError::Authority(AuthorityFailed::CheckFailed { .. }))
    ));
    let (another_fake, _control) = FakeLedger::open().authority();
    assert!(matches!(
        allowance.work(&key(), another_fake).await,
        Err(WorkError::Authority(AuthorityFailed::CheckFailed { .. }))
    ));
}

// ---- C96 ---------------------------------------------------------------------------------------

pub(super) async fn c96(fx: &Fixture) {
    let ran = count();
    let (allowance, ..) = money(fx, usd(10_000)).await;
    let (work_key, phase_key) = (key(), key());
    let worker = Worker::of(fx).await;
    let work = allowance.work(&work_key, worker.authority()).await.must();
    let phase = work.cap(&phase_key, usd(1_000)).await.must();
    let route = phase.spend().route();

    buy_stated(&phase.spend(), 100, &ran).await.must();
    fx.flush().await;
    let in_flight = admit(fx, &route, 300).await;
    let corrected = admit(fx, &route, 200).await;
    settle(fx, &corrected, unknown(None)).await.must();

    // Costs are still out, so the close says so.
    let closed = phase.close().await.must();
    assert!(
        matches!(
            closed,
            Sum::Open {
                open_calls: 1,
                unknown_calls: 1,
                ..
            }
        ),
        "a close is never Final over costs still unknown: {closed:?}"
    );
    assert_eq!(phase.close().await.must(), closed, "closing again is safe");
    let reservations = phase.reservation_ids().await.must();
    assert_eq!(reservations.len(), 3);
    assert!(reservations.contains(&in_flight.id) && reservations.contains(&corrected.id));
    assert_eq!(fx.ledger.work_reservations(work_key, &[phase_key]).await.must(), Some(reservations));

    assert!(
        sealed(&buy_stated(&phase.spend(), 1, &ran).await),
        "closed money stays closed"
    );
    let recovered = work.cap(&phase_key, usd(1_000)).await.must();
    assert!(
        sealed(&buy_stated(&recovered.spend(), 1, &ran).await),
        "recovering a scope does not reopen it"
    );
    assert!(matches!(
        work.cap(&phase_key, usd(2_000)).await,
        Err(WorkError::NumbersChanged { .. })
    ));

    // The bills arrive after the close, and after the worker is gone: no check stands in front of a receipt.
    worker.lose().await;
    settle(fx, &in_flight, stated(250)).await.must();
    settle(fx, &corrected, stated(150)).await.must();
    let after = sum_of_work(fx, work_key).await;
    assert!(
        is_final(&after, 100 + 250 + 150),
        "late bills are counted: {after:?}"
    );

    let later = Worker::of(fx).await;
    let open_key = key();
    let root = allowance.work(&open_key, later.authority()).await.must();
    let child = root.cap(&key(), usd(10)).await.must();
    let closed = root.close().await.must();
    assert!(is_final(&closed, 0));
    assert!(
        sealed(&buy_stated(&child.spend(), 1, &ran).await),
        "a close takes the scopes below it"
    );
    assert_eq!(
        root.cap(&key(), usd(1)).await.must_err(),
        WorkError::Sealed {
            reason: SealReason::Finished
        },
        "and no new child can start under it"
    );
}

// ---- C97 ---------------------------------------------------------------------------------------

pub(super) async fn c97(fx: &Fixture) {
    let ran = count();
    let (allowance, ..) = money(fx, usd(10_000)).await;
    let worker = Worker::of(fx).await;

    let callback_key = key();
    let inside = allowance
        .with_work(&callback_key, async |_spend| {
            allowance
                .work(&callback_key, worker.authority())
                .await
                .err()
        })
        .await
        .must();
    assert_eq!(
        inside.value,
        Some(WorkError::HeldByCallback),
        "a running callback's key"
    );
    assert_eq!(
        allowance
            .work(&callback_key, worker.authority())
            .await
            .must_err(),
        WorkError::HeldByCallback,
        "and one that has ended"
    );

    let work_key = key();
    let work = allowance.work(&work_key, worker.authority()).await.must();
    assert!(matches!(
        allowance.with_work(&work_key, async |_spend| ()).await,
        Err(CapError::KeyInUse)
    ));

    // A callback cap under named work ends with its closure, and takes nothing above it along.
    let spend = work.spend();
    let losing = Worker::of(fx).await;
    let doomed_key = key();
    let doomed = allowance.work(&doomed_key, losing.authority()).await.must();
    let doomed_spend = doomed.spend();
    let inner = doomed_spend
        .with_cap(usd(500), async |sub| {
            buy_stated(&sub, 50, &ran).await.must();
            fx.flush().await;
            losing.lose().await;
        })
        .await
        .must();
    assert!(
        matches!(inner.cap_spent, Spent::Sealed(ref sum) if is_final(sum, 50)),
        "a lost worker's private cap still closes, with its cost: {:?}",
        inner.cap_spent
    );
    assert!(
        is_final(&sum_of_work(fx, doomed_key).await, 50),
        "the cost is on the shared scope"
    );
    let successor = Worker::of(fx).await;
    let doomed = allowance.work(&doomed_key, successor.authority()).await;
    assert!(
        doomed.is_ok(),
        "and the shared scope is still there to recover: {doomed:?}"
    );
    buy_stated(&spend, 1, &ran).await.must();
    fx.flush().await;

    // A sweep cannot end named work, and every aged hold stays where a sweep can find it.
    let route = work.spend().route();
    let held = admit(fx, &route, 70).await;
    assert_eq!(
        fx.ledger.seal_swept(&work_key).await.must_err(),
        LifecycleError::NamedWork(work_key)
    );
    let page = Page {
        limit: NonZeroU32::new(100).must_with("not zero"),
        after: None,
    };
    let stale = fx
        .ledger
        .stale_open_meters(Duration::ZERO, page)
        .await
        .must();
    assert!(
        stale.meters.iter().any(|m| m.key == work_key),
        "a sweep still sees named work's held call"
    );
    let swept = fx
        .ledger
        .close_abandoned(
            Abandon::Caps(&[work_key]),
            Duration::ZERO,
            NonZeroU32::new(10).must_with("not zero"),
        )
        .await
        .must();
    assert_eq!(swept.closed, 1, "and can close the hold");
    assert!(
        matches!(charge(fx, held.id).await, Charge::Unknown { .. }),
        "as Unknown"
    );

    let closed = work.close().await.must();
    assert!(
        matches!(
            closed,
            Sum::Open {
                unknown_calls: 1,
                ..
            }
        ),
        "named work ends by its own close: {closed:?}"
    );
    assert_eq!(
        fx.ledger.seal_swept(&work_key).await.must_err(),
        LifecycleError::NamedWork(work_key),
        "and is still never swept"
    );
    assert!(matches!(
        allowance.with_work(&work_key, async |_spend| ()).await,
        Err(CapError::Sealed { .. })
    ));
}

// ---- C98 ---------------------------------------------------------------------------------------

/// Waits until `count` sessions in this database are blocked on a lock, so an order below is forced.
async fn blocked(pool: &PgPool, count: i64) {
    within("the sessions to block", async {
        loop {
            let waiting: i64 = sqlx::query_scalar(
                "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND datname = current_database()",
            )
            .fetch_one(pool)
            .await
            .must();
            if waiting >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

/// Holds `work`'s root meter, which a reserve and a close both need after their authority check.
async fn hold_the_money(pool: &PgPool, work: &WorkKey) -> Transaction<'static, Postgres> {
    let mut tx = pool.begin().await.must();
    sqlx::query("SELECT 1 FROM budget.meter WHERE work_key = $1 FOR NO KEY UPDATE")
        .bind(work.uuid())
        .fetch_one(&mut *tx)
        .await
        .must();
    tx
}

/// A new worker's change of the owner row, not yet committed.
async fn takeover(pool: &PgPool, row: Uuid) -> Transaction<'static, Postgres> {
    let mut tx = pool.begin().await.must();
    sqlx::query("UPDATE contract_owner SET token = gen_random_uuid() WHERE work = $1")
        .bind(row)
        .execute(&mut *tx)
        .await
        .must();
    tx
}

fn spawn_buy(spend: Spend, micro: i64, ran: &Arc<AtomicUsize>) -> tokio::task::JoinHandle<Bought> {
    let ran = ran.clone();
    tokio::spawn(async move { buy_stated(&spend, micro, &ran).await })
}

pub(super) async fn c98(fx: &Fixture) {
    one_connection_is_enough(fx).await;
    ownership_comes_before_the_money_locks(fx).await;
    a_takeover_that_commits_first_refuses_what_waits_behind_it(fx).await;
    a_purchase_that_commits_first_keeps_its_receipt(fx).await;
    a_purchase_and_a_close_go_in_the_order_they_took_the_row(fx).await;
}

/// The check, the money and the commit run on one connection: on a pool of one, a second acquire would never answer. A full
/// `PgLedger` keeps connections spare for its outbox, so this drives the engine, where each of these steps lives.
async fn one_connection_is_enough(fx: &Fixture) {
    let (_allowance, _payer, akey) = money(fx, usd(10_000)).await;
    let worker = Worker::of(fx).await;
    let authority = worker.authority();
    let pool = PgPoolOptions::new()
        .max_connections(1)
        .acquire_timeout(Duration::from_secs(5))
        .connect(&fx.pg().scratch.url())
        .await
        .must();
    let core = PgCore {
        pool: pool.clone(),
        policy: super::fixture::suite_policy(),
        clock: fx.clock.clock(),
        permits: Semaphore::new(1),
    };

    let root = core
        .open_work(akey.allowance(), &key(), &authority)
        .await
        .must();
    let phase = core
        .open_named_cap(root, &key(), usd(100), &authority)
        .await
        .must();
    let child = core
        .open_nested(phase, usd(50), Some(&authority))
        .await
        .must();
    let route = Route::Cap(child);
    let reserved = core
        .reserve(
            new_key(),
            hold(10),
            &route,
            &Attempt::new(),
            Weighed::AtTheLimit,
            Some(&authority),
        )
        .await
        .must();
    let Reserve::Admitted(admitted) = reserved else {
        panic!("{reserved:?}");
    };
    core.settle(&admitted.ticket, stated(10)).await.must();
    let closed = sum_of(core.close_work(phase, &authority).await.must());
    assert!(
        is_final(&closed, 10),
        "the close read the settled cost on the same pool: {closed:?}"
    );
    pool.close().await;
}

async fn ownership_comes_before_the_money_locks(fx: &Fixture) {
    let pool = fx.pg().pool.clone();
    let ran = count();
    let (allowance, ..) = money(fx, usd(10_000)).await;
    let worker = Worker::of(fx).await;
    let work_key = key();
    let work = allowance.work(&work_key, worker.authority()).await.must();
    let money = hold_the_money(&pool, &work_key).await;
    let purchase = spawn_buy(work.spend(), 5, &ran);
    blocked(&pool, 1).await;
    let free = sqlx::query("SELECT 1 FROM contract_owner WHERE work = $1 FOR UPDATE NOWAIT")
        .bind(worker.row())
        .fetch_optional(&pool)
        .await;
    assert!(
        free.is_err(),
        "a purchase waiting at the money already holds the owner row"
    );
    money.commit().await.must();
    purchase.await.must().must();
}

async fn a_takeover_that_commits_first_refuses_what_waits_behind_it(fx: &Fixture) {
    let pool = fx.pg().pool.clone();
    let ran = count();
    let (allowance, ..) = money(fx, usd(10_000)).await;
    let worker = Worker::of(fx).await;
    let work_key = key();
    let work = Arc::new(allowance.work(&work_key, worker.authority()).await.must());
    let moving = takeover(&pool, worker.row()).await;

    let purchase = spawn_buy(work.spend(), 5, &ran);
    blocked(&pool, 1).await;
    let opening = {
        let work = work.clone();
        tokio::spawn(async move { work.cap(&key(), usd(1)).await.map(|_child| ()) })
    };
    blocked(&pool, 2).await;
    let closing = {
        let work = work.clone();
        tokio::spawn(async move { work.close().await })
    };
    blocked(&pool, 3).await;
    moving.commit().await.must();

    assert!(refused_as_lost(&purchase.await.must()));
    assert_eq!(seen(&ran), 0, "no provider ran");
    assert_eq!(
        opening.await.must(),
        Err(WorkError::Authority(AuthorityFailed::Lost))
    );
    assert_eq!(
        closing.await.must(),
        Err(WorkError::Authority(AuthorityFailed::Lost))
    );
    assert!(is_final(&sum_of_work(fx, work_key).await, 0));
}

async fn a_purchase_that_commits_first_keeps_its_receipt(fx: &Fixture) {
    let pool = fx.pg().pool.clone();
    let ran = count();
    let (allowance, ..) = money(fx, usd(10_000)).await;
    let worker = Worker::of(fx).await;
    let work_key = key();
    let work = allowance.work(&work_key, worker.authority()).await.must();
    let money = hold_the_money(&pool, &work_key).await;
    let purchase = spawn_buy(work.spend(), 5, &ran);
    blocked(&pool, 1).await;
    let moving = {
        let (pool, row) = (pool.clone(), worker.row());
        tokio::spawn(async move { takeover(&pool, row).await.commit().await })
    };
    blocked(&pool, 2).await;
    money.commit().await.must();

    purchase.await.must().must();
    moving.await.must().must();
    assert_eq!(seen(&ran), 1, "it was admitted first, so it went out");
    assert!(
        refused_as_lost(&buy_stated(&work.spend(), 5, &ran).await),
        "and the next one is refused"
    );
    assert!(
        is_final(&sum_of_work(fx, work_key).await, 5),
        "its receipt was not fenced"
    );
}

async fn a_purchase_and_a_close_go_in_the_order_they_took_the_row(fx: &Fixture) {
    let pool = fx.pg().pool.clone();
    let ran = count();
    let (allowance, ..) = money(fx, usd(10_000)).await;

    let worker = Worker::of(fx).await;
    let work_key = key();
    let work = Arc::new(allowance.work(&work_key, worker.authority()).await.must());
    let money = hold_the_money(&pool, &work_key).await;
    let purchase = spawn_buy(work.spend(), 5, &ran);
    blocked(&pool, 1).await;
    let closing = {
        let work = work.clone();
        tokio::spawn(async move { work.close().await })
    };
    blocked(&pool, 2).await;
    money.commit().await.must();
    purchase.await.must().must();
    closing.await.must().must();
    assert!(
        is_final(&sum_of_work(fx, work_key).await, 5),
        "the purchase came first, and its bill lands on the closed scope"
    );

    let worker = Worker::of(fx).await;
    let work_key = key();
    let work = Arc::new(allowance.work(&work_key, worker.authority()).await.must());
    let money = hold_the_money(&pool, &work_key).await;
    let closing = {
        let work = work.clone();
        tokio::spawn(async move { work.close().await })
    };
    blocked(&pool, 1).await;
    let called = seen(&ran);
    let purchase = spawn_buy(work.spend(), 5, &ran);
    blocked(&pool, 2).await;
    money.commit().await.must();
    assert!(is_final(&closing.await.must().must(), 0));
    assert!(sealed(&purchase.await.must()), "the close came first");
    assert_eq!(seen(&ran), called, "no provider ran");
}

// ---- C100 to C105: the daily-limit refusal -----------------------------------------------------

/// Money whose payer has `day_cap` for the day and an allowance that never decides first.
async fn day_capped(fx: &Fixture, day_cap: i64) -> (Allowance, Payer) {
    let payer = fx.capped_payer(DayCap::Limited(usd(day_cap))).await;
    let akey = crate::fakes::test_allowance_key();
    (fx.allowance(payer, &akey, usd(1_000_000)).await.must(), payer)
}

fn refusal(bought: Bought) -> Exhausted {
    match bought {
        Err(PayError::OutOfMoney(refused)) => refused,
        other => panic!("expected a money refusal, found {other:?}"),
    }
}

async fn start_job(spend: &Spend, micro: i64, ran: &Arc<AtomicUsize>) -> Result<(), StartFailed> {
    let ran = ran.clone();
    spend
        .with_room(hold(micro), move |_job| async move {
            ran.fetch_add(1, Ordering::SeqCst);
        })
        .await
}

fn start_refusal(answer: Result<(), StartFailed>) -> Exhausted {
    match answer {
        Err(StartFailed::OutOfMoney(refused)) => refused,
        other => panic!("expected a money refusal, found {other:?}"),
    }
}

fn ledger_down(bought: &Bought) -> bool {
    matches!(
        bought,
        Err(PayError::Stopped(Stopped::LedgerDown {
            fault: LedgerFault::Unavailable,
            ..
        }))
    )
}

fn calls_of(fx: &Fixture, op: Op) -> usize {
    fx.st.calls().iter().filter(|call| call.op == op).count()
}

pub(super) async fn c100(fx: &Fixture) {
    let ran = count();
    let (allowance, _) = day_capped(fx, 1_000).await;
    let worker = Worker::of(fx).await;
    let work_key = key();
    let work = allowance.work(&work_key, worker.authority()).await.must();
    let phase = work.cap(&key(), usd(10_000)).await.must();
    let sibling = work.cap(&key(), usd(10_000)).await.must();
    assert_eq!(work.daily_limit_refusal().await.must(), None);

    let spend = phase.spend();
    buy_stated(&spend, 600, &ran).await.must();
    fx.flush().await;
    let first = refusal(buy_stated(&spend, 500, &ran).await);
    assert_eq!(
        first,
        Exhausted {
            day: today(fx),
            limit: Limit::PayerDay,
            cap: usd(1_000),
            settled: usd(600),
            unconfirmed: usd(0),
            asked: usd(500),
        }
    );
    assert_eq!(seen(&ran), 1, "no provider ran for the refusal");
    for scope in [&work, &phase, &sibling] {
        assert_eq!(
            scope.daily_limit_refusal().await.must(),
            Some(first),
            "any scope answers for the whole family"
        );
    }
    assert_eq!(spend.daily_limit_refusal(), Some(first));
    assert_eq!(
        work.spend().daily_limit_refusal(),
        None,
        "memory belongs to one attempt, the saved row to the work"
    );

    let later = refusal(buy_stated(&spend, 700, &ran).await);
    assert_eq!(later.asked, usd(700), "a later call gets its own answer");
    fx.clock.advance(Duration::from_secs(86_400));
    let tomorrow = refusal(buy_stated(&spend, 1_500, &ran).await);
    assert_ne!(tomorrow.day, first.day);
    assert_eq!(
        work.daily_limit_refusal().await.must(),
        Some(first),
        "neither a later refusal nor a later day rewrites the first"
    );

    let nested = allowance.work(&key(), worker.authority()).await.must();
    let heard = nested
        .spend()
        .with_cap(usd(5_000), async |sub| buy_stated(&sub, 1_500, &ran).await)
        .await
        .must();
    assert_eq!(
        nested.daily_limit_refusal().await.must(),
        Some(refusal(heard.value)),
        "a callback cap under named work reaches its root"
    );

    work.close().await.must();
    assert_eq!(work.daily_limit_refusal().await.must(), Some(first), "closing keeps it");
    worker.lose().await;
    assert_eq!(
        work.daily_limit_refusal().await.must(),
        Some(first),
        "a replaced worker's handle reads it: the read asks for no authority"
    );
    let next = Worker::of(fx).await;
    let found = allowance.work(&work_key, next.authority()).await.must();
    assert_eq!(found.daily_limit_refusal().await.must(), Some(first));
    let fresh = allowance.work(&key(), next.authority()).await.must();
    assert_eq!(fresh.daily_limit_refusal().await.must(), None, "a new root starts with none");
}

pub(super) async fn c101(fx: &Fixture) {
    let ran = count();
    let (allowance, _) = day_capped(fx, 1_000).await;
    let worker = Worker::of(fx).await;
    let filler = allowance.work(&key(), worker.authority()).await.must();
    buy_stated(&filler.spend(), 600, &ran).await.must();
    fx.flush().await;

    let work_key = key();
    let work = allowance.work(&work_key, worker.authority()).await.must();
    let spend = work.spend();
    let before = seen(&ran);
    let refused = start_refusal(start_job(&spend, 500, &ran).await);
    assert_eq!(seen(&ran), before, "the refused job did not run");
    assert_eq!((refused.limit, refused.asked), (Limit::PayerDay, usd(500)));
    assert_eq!(work.daily_limit_refusal().await.must(), Some(refused));
    assert_eq!(spend.daily_limit_refusal(), Some(refused));
    assert!(
        is_final(&sum_of_work(fx, work_key).await, 0),
        "it made no reservation, so the saved row stands on nothing else"
    );

    let old_key = key();
    let old_work = allowance.work(&old_key, worker.authority()).await.must();
    let old_spend = old_work.spend();
    worker.lose().await;
    assert!(
        refused_as_lost(&buy_stated(&old_spend, 500, &ran).await),
        "buying stays fenced: ownership is asked before money"
    );
    assert_eq!(old_work.daily_limit_refusal().await.must(), None, "and that saves nothing");
    assert_eq!(old_spend.daily_limit_refusal(), None);
    let before = seen(&ran);
    start_job(&old_spend, 1, &ran).await.must();
    assert_eq!(seen(&ran), before + 1, "with room the start check stays local, as C95 says");

    let heard = start_refusal(start_job(&old_spend, 500, &ran).await);
    assert_eq!(heard.limit, Limit::PayerDay, "with none it says so, which is true");
    let next = Worker::of(fx).await;
    let found = allowance.work(&old_key, next.authority()).await.must();
    assert_eq!(
        found.daily_limit_refusal().await.must(),
        Some(heard),
        "the next worker reads what the replaced worker heard"
    );
}

pub(super) async fn c102(fx: &Fixture) {
    let ran = count();
    let (allowance, payer) = day_capped(fx, 1_000).await;
    let worker = Worker::of(fx).await;

    let work = allowance.work(&key(), worker.authority()).await.must();
    let child = work.cap(&key(), usd(1)).await.must();
    let spend = child.spend();
    assert_eq!(refusal(buy_stated(&spend, 2, &ran).await).limit, Limit::Meter);
    assert_eq!(start_refusal(start_job(&spend, 2, &ran).await).limit, Limit::Meter);
    assert_eq!(spend.daily_limit_refusal(), None);
    assert_eq!(work.daily_limit_refusal().await.must(), None);

    let thin_key = crate::fakes::test_allowance_key();
    let thin = fx.allowance(payer, &thin_key, usd(1)).await.must();
    let thin_work = thin.work(&key(), worker.authority()).await.must();
    let spend = thin_work.spend();
    assert_eq!(refusal(buy_stated(&spend, 2, &ran).await).limit, Limit::Allowance);
    assert_eq!(spend.daily_limit_refusal(), None);
    assert_eq!(thin_work.daily_limit_refusal().await.must(), None);

    let capped = allowance
        .with_work(&key(), async |spend| {
            let bought = buy_stated(&spend, 2_000, &ran).await;
            (bought, spend.daily_limit_refusal())
        })
        .await
        .must();
    let (bought, remembered) = capped.value;
    let refused = refusal(bought);
    assert_eq!(refused.limit, Limit::PayerDay);
    assert_eq!(remembered, Some(refused), "a callback's refusal stays in its memory");

    let no_money = fx.ambient_payer(DayCap::Limited(usd(0))).await;
    let ambient = fx.ambient_spend(no_money, CancelCheck::never());
    let refused = refusal(buy_stated(&ambient, 1, &ran).await);
    assert_eq!(ambient.daily_limit_refusal(), Some(refused), "so does an ambient one");
    let at_start = start_refusal(start_job(&ambient, 2, &ran).await);
    assert_eq!(at_start.limit, Limit::PayerDay);

    assert_eq!(
        calls_of(fx, Op::KeepDailyLimitRefusal),
        0,
        "no limit but the day, and no work but named work, asks to save anything"
    );

    let unit = fx.unit(usd(1_000), usd(1_000)).await;
    let saved = fx.engine.keep_daily_limit_refusal(unit.root, refused).await;
    assert!(
        saved.must_err().is_bug(),
        "a callback's root can hold no refusal, on either ledger"
    );
}

pub(super) async fn c103(fx: &Fixture) {
    let ran = count();
    let (allowance, _) = day_capped(fx, 0).await;
    let worker = Worker::of(fx).await;
    let fails = || Script::FailNext {
        op: Op::KeepDailyLimitRefusal,
        fault: LedgerFault::Unavailable,
    };
    let loses_its_reply = || Script::FailAfterCommit {
        op: Op::KeepDailyLimitRefusal,
        fault: LedgerFault::Unavailable,
    };

    // A save that never happened: no refusal is told, and memory stays empty, because a reader of it would call this a daily pause.
    let work = allowance.work(&key(), worker.authority()).await.must();
    let spend = work.spend();
    fx.st.push(fails());
    assert!(ledger_down(&buy_stated(&spend, 1, &ran).await));
    fx.st.push(fails());
    assert!(matches!(
        start_job(&spend, 1, &ran).await,
        Err(StartFailed::Ledger(LedgerFault::Unavailable))
    ));
    assert_eq!(spend.daily_limit_refusal(), None);
    assert_eq!(work.daily_limit_refusal().await.must(), None);

    // A save that committed and lost its reply is the same fault to the caller, and the row is there for whoever asks.
    fx.st.push(loses_its_reply());
    assert!(ledger_down(&buy_stated(&spend, 1, &ran).await));
    assert_eq!(spend.daily_limit_refusal(), None);
    let saved = work.daily_limit_refusal().await.must().must();
    assert_eq!((saved.limit, saved.asked), (Limit::PayerDay, usd(1)));
    let retried = refusal(buy_stated(&spend, 2, &ran).await);
    assert_eq!(spend.daily_limit_refusal(), Some(retried), "asked again, the refusal is told");
    assert_eq!(work.daily_limit_refusal().await.must(), Some(saved), "and the row keeps the first");

    let other = allowance.work(&key(), worker.authority()).await.must();
    let other_spend = other.spend();
    fx.st.push(loses_its_reply());
    assert!(matches!(
        start_job(&other_spend, 3, &ran).await,
        Err(StartFailed::Ledger(LedgerFault::Unavailable))
    ));
    assert_eq!(other_spend.daily_limit_refusal(), None);
    let saved = other.daily_limit_refusal().await.must().must();
    assert_eq!(saved.asked, usd(3));

    fx.st.push(Script::FailNext {
        op: Op::DailyLimitRefusal,
        fault: LedgerFault::Unavailable,
    });
    assert_eq!(
        work.daily_limit_refusal().await.must_err(),
        LedgerFault::Unavailable,
        "a read that fails is a fault, never \"nothing saved\""
    );
    let nowhere = WorkKey::from_test_name("never opened").meter();
    assert!(
        fx.engine.daily_limit_refusal(nowhere).await.must_err().is_bug(),
        "and so is a meter that is not there"
    );

    fx.flush().await;
    assert_eq!(calls_of(fx, Op::Void), 0, "a refused call was never admitted, so nothing is voided");
    assert_eq!(seen(&ran), 0, "no provider ran and no job started");
}

pub(super) async fn c104(fx: &Fixture) {
    let (allowance, _) = day_capped(fx, 0).await;
    let worker = Worker::of(fx).await;
    let work = allowance.work(&key(), worker.authority()).await.must();
    let spend = work.spend();
    fx.st.push(Script::StallBefore(Op::KeepDailyLimitRefusal));
    fx.warm_sockets().await;

    let (doomed, st, ran) = (spend.clone(), fx.st.clone(), count());
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .must();
        rt.block_on(async move {
            tokio::spawn(async move {
                // The runtime ends under this call: no outcome is ever read.
                crate::util::lose_reply(buy_stated(&doomed, 1, &ran).await);
            });
            // The runtime dies only once the script holds the task inside its save, so this is that moment and no other.
            within("the task to reach its save", async {
                while !st.calls().iter().any(|call| call.op == Op::KeepDailyLimitRefusal) {
                    tokio::task::yield_now().await;
                }
            })
            .await;
        });
        drop(rt);
        crate::util::sent_or_gone(done_tx.send(()));
    });
    // A thread that panicked never sends, and a task that never reached its save would prove nothing about what its death voids.
    done_rx.await.must_with("the runtime to die inside the save");
    fx.st.release_for_suite(Op::KeepDailyLimitRefusal);
    fx.flush().await;

    assert_eq!(
        calls_of(fx, Op::Void),
        0,
        "the call is known refused, so a task killed during its save has nothing to void"
    );
    assert_eq!(spend.daily_limit_refusal(), None, "the save never finished");
    assert_eq!(work.daily_limit_refusal().await.must(), None);
    let refused = refusal(buy_stated(&spend, 1, &count()).await);
    assert_eq!(
        work.daily_limit_refusal().await.must(),
        Some(refused),
        "the next attempt saves it"
    );
}

const SAVE_A_ROW: &str = "INSERT INTO budget.day_refusal
    (root_meter, day, cap_micro_usd, settled_micro_usd, unconfirmed_micro_usd, asked_micro_usd)
    VALUES ($1, $2, 0, 0, 0, 9)";

/// Two workers of one root refused at once, each held inside its save behind an uncommitted row, so both saves overlap by force.
async fn two_saves_wait_behind_a_third(fx: &Fixture, third_commits: bool) {
    let pool = &fx.pg().pool;
    let ran = count();
    let (allowance, _) = day_capped(fx, 0).await;
    let worker = Worker::of(fx).await;
    let work_key = key();
    let work = allowance.work(&work_key, worker.authority()).await.must();
    let mut third = pool.begin().await.must();
    sqlx::query(SAVE_A_ROW)
        .bind(work_key.meter())
        .bind(today(fx).date())
        .execute(&mut *third)
        .await
        .must();

    let one = spawn_buy(work.spend(), 1, &ran);
    let two = spawn_buy(work.spend(), 2, &ran);
    blocked(pool, 2).await;
    assert!(
        !one.is_finished() && !two.is_finished(),
        "no refusal is told before its row commits"
    );
    assert_eq!(work.daily_limit_refusal().await.must(), None, "and no reader sees one yet");
    if third_commits {
        third.commit().await.must();
    } else {
        third.rollback().await.must();
    }
    let (one, two) = (refusal(one.await.must()), refusal(two.await.must()));
    assert_eq!((one.asked, two.asked), (usd(1), usd(2)), "each caller hears its own refusal");

    let saved = work.daily_limit_refusal().await.must().must();
    if third_commits {
        assert_eq!(saved.asked, usd(9), "the first to commit stands");
    } else {
        assert!(saved == one || saved == two, "one of the two that waited is saved whole: {saved:?}");
    }
    let rows: i64 = sqlx::query_scalar("SELECT count(*) FROM budget.day_refusal WHERE root_meter = $1")
        .bind(work_key.meter())
        .fetch_one(pool)
        .await
        .must();
    assert_eq!(rows, 1, "one root keeps one refusal");
}

pub(super) async fn c105(fx: &Fixture) {
    two_saves_wait_behind_a_third(fx, true).await;
    two_saves_wait_behind_a_third(fx, false).await;
}

pub(super) async fn c107(fx: &Fixture) {
    use crate::cap::PurchaseError;
    use crate::ReservationId;
    let payer = fx.capped_payer(DayCap::Limited(usd(100))).await;
    let a = fx.allowance(payer, &crate::fakes::test_allowance_key(), usd(1000)).await.must();
    let b = fx.allowance(payer, &crate::fakes::test_allowance_key(), usd(1000)).await.must();
    let worker = Worker::of(fx).await;
    let a = a.work(&key(), worker.authority()).await.must();
    let b = b.work(&key(), worker.authority()).await.must();
    let day1 = crate::Day::of(fx.clock.now());
    let old = ReservationId::for_new_row();
    let previous = a.reserve_purchase(old, price(70)).await.must();
    // Same-day open purchase is counted once (never double-counted as carried).
    let adm_day1 = fx.ledger.admission(Scope::PayerDay { payer: payer.into(), day: day1 }).await.must();
    assert_eq!((adm_day1.counted.at_most(), adm_day1.unconfirmed), (usd(70), usd(70)));
    fx.clock.advance(Duration::from_secs(86400));
    // `Reads::admission(PayerDay)` must include carried prior-day open purchases, matching `day_verdict`.
    let day2 = crate::Day::of(fx.clock.now());
    let adm = fx.ledger.admission(Scope::PayerDay { payer: payer.into(), day: day2 }).await.must();
    assert_eq!((adm.counted.at_most(), adm.unconfirmed), (usd(70), usd(70)));
    let new = ReservationId::for_new_row();
    assert!(matches!(b.reserve_purchase(new,price(40)).await, Err(PurchaseError::Exhausted(e)) if e.unconfirmed == usd(70)));
    let current = b.reserve_purchase(new,price(30)).await.must();
    // Day 2 counts 70 carried + 30 today; Day 1 must NOT count Day 2's open purchase.
    let adm_day2 = fx.ledger.admission(Scope::PayerDay { payer: payer.into(), day: day2 }).await.must();
    assert_eq!((adm_day2.counted.at_most(), adm_day2.unconfirmed), (usd(100), usd(100)));
    let adm_day1_after = fx.ledger.admission(Scope::PayerDay { payer: payer.into(), day: day1 }).await.must();
    assert_eq!((adm_day1_after.counted.at_most(), adm_day1_after.unconfirmed), (usd(70), usd(70)));
    assert!(matches!(a.reserve_purchase(old,price(71)).await, Err(PurchaseError::TermsChanged(_))));
    previous.settle(price(55)).await.must();
    a.reserve_purchase(old,price(70)).await.must().settle(price(55)).await.must();
    assert!(matches!(previous.settle(price(56)).await, Err(PurchaseError::CostChanged{..})));
    current.settle_free().await.must();
    assert_eq!(a.close().await.must(), Sum::Final {total: usd(55), listed: Usd::ZERO});
    assert_eq!(b.close().await.must(), Sum::Final {total: Usd::ZERO, listed: Usd::ZERO});
}

pub(super) async fn c108(fx: &Fixture) {
    let payer = fx.capped_payer(DayCap::Limited(usd(500_000))).await;
    let allowance = fx.allowance(payer, &crate::fakes::test_allowance_key(), usd(500_000)).await.must();
    let worker = Worker::of(fx).await;
    let work_key = key();
    let work = allowance.work(&work_key, worker.authority()).await.must();
    let purchase = work.reserve_purchase(crate::ReservationId::for_new_row(), price(500_000)).await.must();

    purchase.settle(price(570_000)).await.must();
    purchase.settle(price(570_000)).await.must();

    let overrun = fx.ledger.overrun(&work_key).await.must().must();
    assert_eq!(overrun.kind, crate::usd::HoldKind::Purchase);
    assert_eq!(overrun.excess, usd(70_000));
    assert_eq!(work.close().await.must().exact(), Some(usd(570_000)));
}
