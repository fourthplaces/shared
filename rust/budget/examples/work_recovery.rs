//! Named work that outlives its worker, end to end. No paid call: each "provider" is a counter, and each cost is simulated.
//!
//!   cargo run -p budget --example work_recovery --locked                   # the fake ledger
//!   cargo run -p budget --example work_recovery --locked -- <postgres url> # the fake, then real Postgres
//!
//! On Postgres, ownership is a real row in a table of this example's own, checked in budget's own transaction, as an app's
//! check would be. Budget depends on nothing that knows what that row means. The url must name a disposable database
//! whose role may create tables: this adds budget's schema and one table, and leaves them there. Each run uses new keys,
//! so it can run again on the same database.
//!
//! Each line prints what was shown and stops the run if it did not hold, so a clean exit means every line held.
//!
//! On Postgres this also starts itself again as a worker, lets that process be refused and save a coarse ending, kills it, and
//! reads the refusal back from a new connection. A reply lost after the save committed is shown on the fake only: nothing outside
//! the crate can lose a reply from real Postgres.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::disallowed_methods,
    reason = "examples assert by panicking and read the wall clock; they are not product code"
)]

use std::error::Error;
use std::io::{BufRead, BufReader};
use std::num::NonZeroU32;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use budget::fakes::{AuthorityControl, FakeLedger, Op, Script};
use budget::ledger::{
    Abandon, Admin, Allowance, AllowanceKey, AmbientPayer, AnyPayer, Authority, CancelCheck,
    CapLedger, Clock, DayCap, LedgerPolicy, LifecycleError, Noun, Page, Payer, Reads, Scope, Setup,
    Sweeps, WorkError, WorkKey,
};
use budget::pg::{PgLedger, PurchaseAuthority};
use budget::{
    AuthorityFailed, Billed, CallCost, Exhausted, LedgerFault, Limit, MeteredFailure, MeteredReply,
    NestError, PayError, Price, Spend, StartFailed, Stopped, Sum, Usd,
};
use sqlx::postgres::PgPoolOptions;
use sqlx::{PgPool, Postgres, Transaction};
use tokio::sync::oneshot;
use uuid::Uuid;

type Fails = Box<dyn Error + Send + Sync>;
type Bought = Result<Billed<MeteredReply<()>>, PayError<MeteredFailure<()>>>;

/// Prints what was shown and stops the run if it did not hold.
fn check(what: &str, held: bool) -> Result<(), Fails> {
    println!("{what}: {held}");
    if held {
        Ok(())
    } else {
        Err(format!("this did not hold: {what}").into())
    }
}

struct Search(Uuid);

impl Noun for Search {
    fn noun_id(&self) -> Uuid {
        self.0
    }
}

fn fresh_key() -> WorkKey {
    WorkKey::from(Uuid::new_v4())
}

/// One simulated paid call, of a stated `cost`, held at `hold`. `provider` counts the calls that really went out.
async fn buy(spend: &Spend, hold: Usd, cost: Usd, provider: &Arc<AtomicUsize>) -> Bought {
    let provider = provider.clone();
    spend
        .pay(Price::new(hold).unwrap(), move || async move {
            provider.fetch_add(1, Ordering::SeqCst);
            Ok(MeteredReply::new((), CallCost::stated(cost)))
        })
        .await
}

fn stopped_by(bought: &Bought, failed: fn(&AuthorityFailed) -> bool) -> bool {
    matches!(bought, Err(PayError::Stopped(Stopped::Authority(why))) if failed(why))
}

fn lost(why: &AuthorityFailed) -> bool {
    *why == AuthorityFailed::Lost
}

fn check_failed(why: &AuthorityFailed) -> bool {
    matches!(why, AuthorityFailed::CheckFailed { .. })
}

/// A start check of `hold`, and whether its closure ran.
async fn start(spend: &Spend, hold: Usd) -> (Result<(), StartFailed>, bool) {
    let ran = AtomicBool::new(false);
    let answer = spend
        .with_room(Price::new(hold).unwrap(), |_job| async {
            ran.store(true, Ordering::SeqCst);
        })
        .await;
    (answer, ran.load(Ordering::SeqCst))
}

/// The refusal a purchase was told, or the run stops.
fn refusal_of(bought: Bought) -> Result<Exhausted, Fails> {
    match bought {
        Err(PayError::OutOfMoney(refused)) => Ok(refused),
        Ok(_) | Err(_) => Err("this purchase was not refused for money".into()),
    }
}

/// The refusal a start check was told, or the run stops.
fn start_refusal_of(answer: Result<(), StartFailed>) -> Result<Exhausted, Fails> {
    match answer {
        Err(StartFailed::OutOfMoney(refused)) => Ok(refused),
        Ok(()) | Err(_) => Err("this start was not refused for money".into()),
    }
}

fn ledger_down(bought: &Bought) -> bool {
    matches!(bought, Err(PayError::Stopped(Stopped::LedgerDown { .. })))
}

/// An ambient payer with no money at all, so each run can refuse it again. Its cap is declared where each ledger is opened.
fn no_money() -> AmbientPayer {
    AmbientPayer::named("work-recovery-no-money")
}

/// An allowance whose payer's day has no room, so every call under it is a daily-limit refusal of zero spent.
async fn dayless<L: CapLedger + Admin + Sync>(ledger: &L) -> Result<Allowance, Fails> {
    let payer = Payer::of(&Search(Uuid::new_v4()));
    ledger.create_payer(payer, DayCap::Limited(Usd::ZERO)).await?;
    let money = AllowanceKey::of(&Search(Uuid::new_v4()));
    Ok(ledger.allowance(payer, &money, Usd::dollars(10)).await?)
}

/// A paid call's result comes back before its receipt is written. A read that must be exact waits for the receipts first,
/// through the same flush an app makes at a graceful exit.
#[async_trait]
trait Receipts {
    async fn written(&self) -> Result<(), Fails>;
}

#[async_trait]
impl Receipts for FakeLedger {
    async fn written(&self) -> Result<(), Fails> {
        self.flush().await;
        Ok(())
    }
}

#[async_trait]
impl Receipts for PgLedger {
    async fn written(&self) -> Result<(), Fails> {
        Ok(self.flush(Duration::from_secs(20)).await?)
    }
}

/// Who owns the work: the part an app supplies, for each backend.
#[async_trait]
trait Owners: Send + Sync {
    /// A new worker takes over. From this moment the previous worker's authority is lost.
    async fn take_over(&self) -> Result<Authority, Fails>;
    /// The current worker's check can no longer answer.
    fn break_check(&self);
    /// How many refusals this ledger has saved so far: a path that must save none leaves this number as it found it.
    async fn saves(&self) -> Result<i64, Fails>;
}

struct FakeOwners<'a> {
    fake: &'a FakeLedger,
    current: Mutex<Option<AuthorityControl>>,
}

#[async_trait]
impl Owners for FakeOwners<'_> {
    async fn take_over(&self) -> Result<Authority, Fails> {
        let (authority, control) = self.fake.authority();
        if let Some(previous) = self.current.lock().unwrap().replace(control) {
            previous.lose();
        }
        Ok(authority)
    }

    fn break_check(&self) {
        if let Some(control) = self.current.lock().unwrap().as_ref() {
            control.fail("the owner store did not answer");
        }
    }

    async fn saves(&self) -> Result<i64, Fails> {
        let calls = self.fake.calls();
        let saves = calls.iter().filter(|call| call.op == Op::KeepDailyLimitRefusal);
        Ok(i64::try_from(saves.count())?)
    }
}

const OWNERS_TABLE: &str =
    "CREATE TABLE IF NOT EXISTS work_recovery_owner (work uuid PRIMARY KEY, token uuid NOT NULL)";
const TAKE_OVER: &str = "INSERT INTO work_recovery_owner (work, token) VALUES ($1, $2)
                         ON CONFLICT (work) DO UPDATE SET token = EXCLUDED.token";
/// What a library saves of a refused call: an ending, with no word of why.
const COARSE_TABLE: &str =
    "CREATE TABLE IF NOT EXISTS work_recovery_coarse (work uuid PRIMARY KEY, ending text NOT NULL)";

/// A worker's claim on one row. The lock it takes is held until budget commits, so a takeover waits for an admission
/// already under way, and an admission that starts after a takeover meets the new token.
struct OwnerRow {
    work: Uuid,
    token: Uuid,
    /// While set, the check asks a table that is not there and gets a real database error.
    broken: Arc<AtomicBool>,
}

#[async_trait]
impl PurchaseAuthority for OwnerRow {
    async fn check_in(&self, tx: &mut Transaction<'_, Postgres>) -> Result<(), AuthorityFailed> {
        let read = if self.broken.load(Ordering::SeqCst) {
            "SELECT token FROM work_recovery_no_such_table WHERE work = $1"
        } else {
            "SELECT token FROM work_recovery_owner WHERE work = $1 FOR UPDATE"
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

struct PgOwners {
    pool: PgPool,
    work: Uuid,
    broken: Mutex<Arc<AtomicBool>>,
}

impl PgOwners {
    fn new(pool: PgPool, work: Uuid) -> PgOwners {
        PgOwners {
            pool,
            work,
            broken: Mutex::new(Arc::default()),
        }
    }

    fn worker(&self, token: Uuid) -> Authority {
        budget::pg::authority(Arc::new(OwnerRow {
            work: self.work,
            token,
            broken: self.broken.lock().unwrap().clone(),
        }))
    }
}

#[async_trait]
impl Owners for PgOwners {
    async fn take_over(&self) -> Result<Authority, Fails> {
        let token = Uuid::new_v4();
        sqlx::query(TAKE_OVER)
            .bind(self.work)
            .bind(token)
            .execute(&self.pool)
            .await?;
        *self.broken.lock().unwrap() = Arc::default();
        Ok(self.worker(token))
    }

    fn break_check(&self) {
        self.broken.lock().unwrap().store(true, Ordering::SeqCst);
    }

    async fn saves(&self) -> Result<i64, Fails> {
        Ok(sqlx::query_scalar("SELECT count(*) FROM budget.day_refusal")
            .fetch_one(&self.pool)
            .await?)
    }
}

/// `first` and `second` are one ledger reached two ways: two pools on Postgres, one object on the fake.
async fn recovery<L>(label: &str, first: &L, second: &L, owners: &dyn Owners) -> Result<(), Fails>
where
    L: CapLedger + Admin + Reads + Sweeps + Receipts + Sync,
{
    println!("=== {label} ===");
    let provider = Arc::new(AtomicUsize::new(0));
    let payer = Payer::named("work-recovery");
    first.create_payer(payer, DayCap::Unmetered).await?;
    let search = Search(Uuid::new_v4());
    let money = AllowanceKey::of(&search);
    let allowance = first.allowance(payer, &money, Usd::dollars(10)).await?;

    // What the app saves before it starts: a retry that made these again would be new work.
    let (root_key, phase_key) = (fresh_key(), fresh_key());
    let one_dollar = Usd::dollars(1);

    let a = owners.take_over().await?;
    let work = allowance.work(&root_key, a.clone()).await?;
    let phase = work.cap(&phase_key, one_dollar).await?;
    let old_spend = phase.spend();
    let bought = buy(&old_spend, Usd::cents(60), Usd::cents(60), &provider).await;
    check("worker A spends 60 cents of its $1 phase", bought.is_ok())?;

    let b = owners.take_over().await?;
    let called = provider.load(Ordering::SeqCst);
    let refused = buy(&old_spend, Usd::cents(1), Usd::cents(1), &provider).await;
    check(
        "after a takeover, A's Spend is refused as lost",
        stopped_by(&refused, lost),
    )?;
    let cloned = old_spend.clone();
    let refused = buy(&cloned, Usd::cents(1), Usd::cents(1), &provider).await;
    check("so is a clone of it", stopped_by(&refused, lost))?;
    let (cancellable, _switch) = old_spend.cancellable();
    let refused = buy(&cancellable, Usd::cents(1), Usd::cents(1), &provider).await;
    check("so is a Spend derived from it", stopped_by(&refused, lost))?;
    check(
        "and no provider was called for any of them",
        provider.load(Ordering::SeqCst) == called,
    )?;
    let child = old_spend.with_cap(Usd::cents(1), async |_sub| ()).await;
    check(
        "A cannot open a callback cap under it",
        matches!(child, Err(NestError::Authority(AuthorityFailed::Lost))),
    )?;
    let child = phase.cap(&fresh_key(), Usd::cents(1)).await;
    check(
        "A cannot open a named child",
        matches!(child, Err(WorkError::Authority(AuthorityFailed::Lost))),
    )?;
    let closed = phase.close().await;
    check(
        "A cannot close the phase",
        matches!(closed, Err(WorkError::Authority(AuthorityFailed::Lost))),
    )?;
    let attached = allowance.work(&root_key, a).await;
    check(
        "A cannot attach to the work again",
        matches!(attached, Err(WorkError::Authority(AuthorityFailed::Lost))),
    )?;

    // The same keys and the same amount, through another pool.
    let allowance_again = second.allowance(payer, &money, Usd::dollars(10)).await?;
    let recovered = allowance_again.work(&root_key, b.clone()).await?;
    let same_phase = recovered.cap(&phase_key, one_dollar).await?;
    let spend = same_phase.spend();
    let refused = buy(&spend, Usd::cents(50), Usd::cents(50), &provider).await;
    check(
        "worker B: 50 cents does not fit, though the allowance has room",
        matches!(&refused, Err(PayError::OutOfMoney(e)) if e.limit == Limit::Meter),
    )?;
    let fits = buy(&spend, Usd::cents(40), Usd::cents(40), &provider).await;
    check("40 cents fits", fits.is_ok())?;

    let changed = recovered.cap(&phase_key, Usd::dollars(2)).await;
    check(
        "the phase's first amount stands",
        matches!(changed, Err(WorkError::NumbersChanged { existing, asked })
            if existing == one_dollar && asked == Usd::dollars(2)),
    )?;
    let elsewhere = recovered.cap(&fresh_key(), Usd::dollars(2)).await?;
    let same_key_other_parent = elsewhere.cap(&phase_key, one_dollar).await?;
    let room = buy(
        &same_key_other_parent.spend(),
        one_dollar,
        Usd::cents(1),
        &provider,
    )
    .await;
    check(
        "one key under another parent is another scope, with its own room",
        room.is_ok(),
    )?;

    let other_money = AllowanceKey::of(&Search(Uuid::new_v4()));
    let other_allowance = first
        .allowance(payer, &other_money, Usd::dollars(1))
        .await?;
    let foreign = other_allowance.work(&root_key, b.clone()).await;
    check(
        "a root key under another allowance is refused",
        matches!(foreign, Err(WorkError::OtherOwner)),
    )?;

    let callback_key = fresh_key();
    let inside = allowance
        .with_work(&callback_key, async |_spend| {
            allowance.work(&callback_key, b.clone()).await.err()
        })
        .await?;
    check(
        "a key a running callback holds cannot be attached to",
        matches!(inside.value, Some(WorkError::HeldByCallback)),
    )?;
    let ended = allowance.work(&callback_key, b.clone()).await;
    check(
        "nor once that callback has ended",
        matches!(ended, Err(WorkError::HeldByCallback)),
    )?;

    // A check that cannot answer stops everything, and is never read as money or as a lost owner.
    let spend = recovered.spend();
    owners.break_check();
    let called = provider.load(Ordering::SeqCst);
    let refused = buy(&spend, Usd::cents(1), Usd::cents(1), &provider).await;
    check(
        "a check that cannot answer refuses a purchase as that",
        stopped_by(&refused, check_failed),
    )?;
    check(
        "and no provider was called",
        provider.load(Ordering::SeqCst) == called,
    )?;
    let child = spend.with_cap(Usd::cents(1), async |_sub| ()).await;
    check(
        "it refuses a callback cap",
        matches!(
            child,
            Err(NestError::Authority(AuthorityFailed::CheckFailed { .. }))
        ),
    )?;
    let child = recovered.cap(&fresh_key(), Usd::cents(1)).await;
    check(
        "it refuses a named child",
        matches!(
            child,
            Err(WorkError::Authority(AuthorityFailed::CheckFailed { .. }))
        ),
    )?;
    let closed = recovered.close().await;
    check(
        "it refuses a close",
        matches!(
            closed,
            Err(WorkError::Authority(AuthorityFailed::CheckFailed { .. }))
        ),
    )?;
    let attached = allowance.work(&root_key, b).await;
    check(
        "it refuses attaching",
        matches!(
            attached,
            Err(WorkError::Authority(AuthorityFailed::CheckFailed { .. }))
        ),
    )?;
    let c = owners.take_over().await?;

    let in_use = allowance.with_work(&root_key, async |_spend| ()).await;
    check("a callback cannot take a named key", in_use.is_err())?;
    let swept = first.seal_swept(&root_key).await;
    check(
        "a sweep is refused on named work",
        matches!(swept, Err(LifecycleError::NamedWork(_))),
    )?;

    // A purchase admitted before a takeover still reaches its receipt.
    first.written().await?;
    second.written().await?;
    let recovered = allowance.work(&root_key, c).await?;
    let late_key = fresh_key();
    let late_phase = recovered.cap(&late_key, one_dollar).await?;
    let late_spend = late_phase.spend();
    let (started, wait_started) = oneshot::channel::<()>();
    let (release, wait_release) = oneshot::channel::<()>();
    let late = tokio::spawn(async move {
        late_spend
            .pay(Price::new(Usd::cents(10)).unwrap(), move || async move {
                started.send(()).unwrap();
                wait_release.await.unwrap();
                Ok::<_, MeteredFailure<()>>(MeteredReply::new((), CallCost::stated(Usd::cents(10))))
            })
            .await
    });
    wait_started.await?;

    let page = Page {
        limit: NonZeroU32::new(1_000).unwrap(),
        after: None,
    };
    let stale = first.stale_open_meters(Duration::ZERO, page).await?;
    check(
        "named work with a held call stays visible to the stale read",
        stale.meters.iter().any(|m| m.key == root_key),
    )?;

    let d = owners.take_over().await?;
    let during = first.spend(Scope::Cap(root_key)).await?.sum();
    check(
        "financial reads see the held call",
        matches!(during, Sum::Open { open_calls: 1, .. }),
    )?;
    release.send(()).unwrap();
    let answered = late.await?;
    check("its result comes back after the takeover", answered.is_ok())?;
    first.written().await?;
    second.written().await?;
    let after = first.spend(Scope::Cap(root_key)).await?.sum();
    let total = |sum: &Sum| match sum {
        Sum::Final { total, .. } => Some(*total),
        Sum::Open { .. } => None,
    };
    check(
        "and its receipt is counted: 60 + 40 + 1 + 10 cents",
        total(&after) == Some(Usd::cents(111)),
    )?;

    // Closing, by the worker that owns the work.
    let recovered = allowance.work(&root_key, d).await?;
    let same_phase = recovered.cap(&phase_key, one_dollar).await?;
    let sum = same_phase.close().await?;
    check(
        "B's successor closes the phase and reads 100 cents",
        total(&sum) == Some(one_dollar),
    )?;
    let again = same_phase.close().await?;
    check("closing again is safe", again == sum)?;
    let spend = same_phase.spend();
    let shut = buy(&spend, Usd::cents(1), Usd::cents(1), &provider).await;
    check(
        "a closed phase admits nothing",
        matches!(shut, Err(PayError::Stopped(Stopped::Sealed { .. }))),
    )?;
    let reopened = recovered.cap(&phase_key, one_dollar).await?;
    let still = buy(&reopened.spend(), Usd::cents(1), Usd::cents(1), &provider).await;
    check(
        "recovering it does not reopen it",
        matches!(still, Err(PayError::Stopped(Stopped::Sealed { .. }))),
    )?;
    let changed = recovered.cap(&phase_key, Usd::dollars(2)).await;
    check(
        "its first amount still stands once closed",
        matches!(changed, Err(WorkError::NumbersChanged { .. })),
    )?;

    let whole = recovered.close().await?;
    check(
        "the root closes, and its sum covers its family",
        total(&whole) == Some(Usd::cents(111)),
    )?;
    let new_child = recovered.cap(&fresh_key(), Usd::cents(1)).await;
    check(
        "a new child under closed work is refused",
        matches!(new_child, Err(WorkError::Sealed { .. })),
    )?;
    let swept = first.seal_swept(&root_key).await;
    check(
        "a sweep is still refused once it has closed",
        matches!(swept, Err(LifecycleError::NamedWork(_))),
    )?;
    let closed = first
        .close_abandoned(
            Abandon::Caps(&[root_key]),
            Duration::ZERO,
            NonZeroU32::new(10).unwrap(),
        )
        .await?;
    check(
        "and there is nothing left for a sweep of holds to close",
        closed.closed == 0,
    )?;
    Ok(())
}

/// What named work keeps of a daily-limit refusal, and what it leaves alone. `first` and `second` as in `recovery`.
async fn daily_limit<L>(
    label: &str,
    first: &L,
    second: &L,
    owners: &dyn Owners,
    ambient: &Spend,
) -> Result<(), Fails>
where
    L: CapLedger + Admin + Reads + Receipts + Sync,
{
    println!("=== {label}: a daily-limit refusal ===");
    let provider = Arc::new(AtomicUsize::new(0));
    let day_cap = Usd::dollars(1);
    let payer = Payer::of(&Search(Uuid::new_v4()));
    first.create_payer(payer, DayCap::Limited(day_cap)).await?;
    let money = AllowanceKey::of(&Search(Uuid::new_v4()));
    let allowance = first.allowance(payer, &money, Usd::dollars(10)).await?;
    let a = owners.take_over().await?;

    let root_key = fresh_key();
    let work = allowance.work(&root_key, a.clone()).await?;
    let phase = work.cap(&fresh_key(), Usd::dollars(5)).await?;
    let sibling = work.cap(&fresh_key(), Usd::dollars(5)).await?;
    check(
        "named work starts with nothing saved",
        work.daily_limit_refusal().await?.is_none(),
    )?;
    let spend = phase.spend();
    let fits = buy(&spend, Usd::cents(60), Usd::cents(60), &provider).await;
    check("60 cents of a $1 day fits", fits.is_ok())?;
    first.written().await?;
    let called = provider.load(Ordering::SeqCst);
    let seen = refusal_of(buy(&spend, Usd::cents(50), Usd::cents(50), &provider).await)?;
    check(
        "50 cents more is refused at the payer's day, every amount exact",
        seen.limit == Limit::PayerDay
            && seen.cap == day_cap
            && seen.settled == Usd::cents(60)
            && seen.unconfirmed == Usd::ZERO
            && seen.asked == Usd::cents(50),
    )?;
    check(
        "and no provider was called",
        provider.load(Ordering::SeqCst) == called,
    )?;
    check(
        "the root reads that exact refusal",
        work.daily_limit_refusal().await? == Some(seen),
    )?;
    check(
        "so does the child that heard it",
        phase.daily_limit_refusal().await? == Some(seen),
    )?;
    check(
        "so does its sibling",
        sibling.daily_limit_refusal().await? == Some(seen),
    )?;
    check(
        "this attempt's memory holds it too",
        spend.daily_limit_refusal() == Some(seen),
    )?;
    check(
        "a new Spend of the same work has no memory of it",
        work.spend().daily_limit_refusal().is_none(),
    )?;
    let elsewhere = second
        .allowance(payer, &money, Usd::dollars(10))
        .await?
        .work(&root_key, a.clone())
        .await?;
    check(
        "a handle through another pool reads it",
        elsewhere.daily_limit_refusal().await? == Some(seen),
    )?;
    let later = refusal_of(buy(&spend, Usd::cents(70), Usd::cents(70), &provider).await)?;
    check("a later refusal gets its own answer", later.asked == Usd::cents(70))?;
    check(
        "and the first one stands",
        work.daily_limit_refusal().await? == Some(seen),
    )?;

    let nested = allowance.work(&fresh_key(), a.clone()).await?;
    let heard = nested
        .spend()
        .with_cap(Usd::dollars(2), async |sub| {
            buy(&sub, Usd::cents(50), Usd::cents(50), &provider).await
        })
        .await?;
    let inside = refusal_of(heard.value)?;
    check(
        "a refusal inside a callback cap under named work reaches the root",
        nested.daily_limit_refusal().await? == Some(inside),
    )?;

    // A start check makes no reservation, so this refusal has no row of its own to stand on.
    let start_key = fresh_key();
    let started = allowance.work(&start_key, a.clone()).await?;
    let (answer, ran) = start(&started.spend(), Usd::cents(50)).await;
    let at_start = start_refusal_of(answer)?;
    check("a start check is refused at the payer's day", at_start.limit == Limit::PayerDay)?;
    check("and its closure did not run", !ran)?;
    check(
        "it reserved nothing",
        matches!(first.spend(Scope::Cap(start_key)).await?.sum(), Sum::Final { total, .. } if total == Usd::ZERO),
    )?;
    check(
        "and the root reads that exact refusal",
        started.daily_limit_refusal().await? == Some(at_start),
    )?;

    // A replaced worker: buying stays fenced, and what its start check truly heard is saved.
    let old_key = fresh_key();
    let old_work = allowance.work(&old_key, a.clone()).await?;
    let old_spend = old_work.spend();
    let b = owners.take_over().await?;
    let saves = owners.saves().await?;
    let refused = buy(&old_spend, Usd::cents(50), Usd::cents(50), &provider).await;
    check(
        "a replaced worker's purchase is still refused as lost",
        stopped_by(&refused, lost),
    )?;
    check(
        "and that saves nothing",
        owners.saves().await? == saves && old_work.daily_limit_refusal().await?.is_none(),
    )?;
    let (answer, ran) = start(&old_spend, Usd::cents(1)).await;
    check(
        "with room its start check still lets it in: the check is local",
        answer.is_ok() && ran,
    )?;
    let (answer, ran) = start(&old_spend, Usd::cents(50)).await;
    let old_heard = start_refusal_of(answer)?;
    check(
        "with no room it is told out of money, which is true",
        old_heard.limit == Limit::PayerDay && !ran,
    )?;
    let recovered = allowance.work(&old_key, b.clone()).await?;
    check(
        "the next worker reads what the replaced worker heard",
        recovered.daily_limit_refusal().await? == Some(old_heard),
    )?;
    check(
        "and the replaced worker's handle can still read it",
        old_work.daily_limit_refusal().await? == Some(old_heard),
    )?;

    recovered.close().await?;
    check(
        "closing the work keeps it",
        recovered.daily_limit_refusal().await? == Some(old_heard),
    )?;
    let reopened = allowance.work(&old_key, b.clone()).await?;
    check(
        "finding closed work again reads it too",
        reopened.daily_limit_refusal().await? == Some(old_heard),
    )?;
    let fresh = allowance.work(&fresh_key(), b.clone()).await?;
    check(
        "a new root starts with nothing saved",
        fresh.daily_limit_refusal().await?.is_none(),
    )?;

    // Every other limit, and work with nothing to come back to, are left as they were.
    let saves = owners.saves().await?;
    let small = allowance.work(&fresh_key(), b.clone()).await?;
    let tiny = small.cap(&fresh_key(), Usd::cents(1)).await?;
    let tiny_spend = tiny.spend();
    let refused = refusal_of(buy(&tiny_spend, Usd::cents(2), Usd::cents(2), &provider).await)?;
    check("a child's own limit is refused as that", refused.limit == Limit::Meter)?;
    check(
        "and is not a daily-limit refusal: nothing saved, nothing in memory",
        small.daily_limit_refusal().await?.is_none()
            && tiny_spend.daily_limit_refusal().is_none()
            && owners.saves().await? == saves,
    )?;
    let thin_money = AllowanceKey::of(&Search(Uuid::new_v4()));
    let thin = first.allowance(payer, &thin_money, Usd::cents(1)).await?;
    let thin_work = thin.work(&fresh_key(), b.clone()).await?;
    let thin_spend = thin_work.spend();
    let refused = refusal_of(buy(&thin_spend, Usd::cents(2), Usd::cents(2), &provider).await)?;
    check("an allowance's limit is refused as that", refused.limit == Limit::Allowance)?;
    check(
        "and is not one either",
        thin_work.daily_limit_refusal().await?.is_none()
            && thin_spend.daily_limit_refusal().is_none()
            && owners.saves().await? == saves,
    )?;

    let capped = allowance
        .with_work(&fresh_key(), async |spend| {
            let bought = buy(&spend, Usd::cents(50), Usd::cents(50), &provider).await;
            (bought, spend.daily_limit_refusal())
        })
        .await?;
    let (bought, remembered) = capped.value;
    let refused = refusal_of(bought)?;
    check(
        "a callback's refusal stays in its memory",
        refused.limit == Limit::PayerDay && remembered == Some(refused),
    )?;
    check("and saves nothing", owners.saves().await? == saves)?;
    let refused = refusal_of(buy(ambient, Usd::cents(1), Usd::cents(1), &provider).await)?;
    check(
        "an ambient refusal stays in its memory",
        refused.limit == Limit::PayerDay && ambient.daily_limit_refusal() == Some(refused),
    )?;
    let (answer, ran) = start(ambient, Usd::cents(1)).await;
    check(
        "so does an ambient start check's",
        start_refusal_of(answer)?.limit == Limit::PayerDay && !ran,
    )?;
    check("and neither saves anything", owners.saves().await? == saves)
}

/// A save that fails, scripted, so each side of its commit is forced. Only a fake can lose the reply of a save that committed.
async fn save_fails_on_fake(fake: &FakeLedger) -> Result<(), Fails> {
    println!("=== fake: a refusal that cannot be saved ===");
    let provider = Arc::new(AtomicUsize::new(0));
    let allowance = dayless(fake).await?;
    let voids = || fake.calls().iter().filter(|call| call.op == Op::Void).count();
    let fail_before = || Script::FailNext {
        op: Op::KeepDailyLimitRefusal,
        fault: LedgerFault::Unavailable,
    };
    let fail_after = || Script::FailAfterCommit {
        op: Op::KeepDailyLimitRefusal,
        fault: LedgerFault::Unavailable,
    };

    let (authority, _control) = fake.authority();
    let work = allowance.work(&fresh_key(), authority.clone()).await?;
    let spend = work.spend();
    let before = voids();
    fake.script(fail_before());
    let refused = buy(&spend, Usd::cents(1), Usd::cents(1), &provider).await;
    check("a purchase whose save fails is a ledger fault, not money", ledger_down(&refused))?;
    check(
        "memory stays empty, so no reader calls it a daily pause",
        spend.daily_limit_refusal().is_none(),
    )?;
    check("nothing was saved", work.daily_limit_refusal().await?.is_none())?;
    fake.script(fail_before());
    let (answer, ran) = start(&spend, Usd::cents(1)).await;
    check(
        "a start whose save fails is a ledger fault too",
        matches!(answer, Err(StartFailed::Ledger(_))) && !ran,
    )?;
    check(
        "memory stays empty there too",
        spend.daily_limit_refusal().is_none() && work.daily_limit_refusal().await?.is_none(),
    )?;
    fake.flush().await;
    check("a refused call is never voided: it was not admitted", voids() == before)?;

    fake.script(fail_after());
    let refused = buy(&spend, Usd::cents(1), Usd::cents(1), &provider).await;
    check("a save whose reply is lost is the same fault", ledger_down(&refused))?;
    check("memory stays empty", spend.daily_limit_refusal().is_none())?;
    let saved = work.daily_limit_refusal().await?;
    check(
        "and the saved row holds the exact refusal",
        matches!(saved, Some(e) if e.limit == Limit::PayerDay && e.asked == Usd::cents(1)),
    )?;
    let retried = refusal_of(buy(&spend, Usd::cents(2), Usd::cents(2), &provider).await)?;
    check(
        "asking again is told the refusal, and memory takes that one",
        spend.daily_limit_refusal() == Some(retried),
    )?;
    check("the row keeps the first", work.daily_limit_refusal().await? == saved)?;

    let other = allowance.work(&fresh_key(), authority).await?;
    let other_spend = other.spend();
    fake.script(fail_after());
    let (answer, ran) = start(&other_spend, Usd::cents(3)).await;
    check(
        "a start whose reply is lost is that fault, with the row saved",
        matches!(answer, Err(StartFailed::Ledger(_)))
            && !ran
            && other_spend.daily_limit_refusal().is_none()
            && matches!(other.daily_limit_refusal().await?, Some(e) if e.asked == Usd::cents(3)),
    )?;

    fake.script(Script::FailNext {
        op: Op::DailyLimitRefusal,
        fault: LedgerFault::Unavailable,
    });
    check(
        "a read that fails is a fault, never \"nothing saved\"",
        work.daily_limit_refusal().await == Err(LedgerFault::Unavailable),
    )?;
    fake.flush().await;
    fake.assert_consistent();
    check("no provider was called in any of this", provider.load(Ordering::SeqCst) == 0)
}

fn policy() -> LedgerPolicy {
    LedgerPolicy {
        seal_wait_ms: NonZeroU32::new(200).unwrap(),
        ..LedgerPolicy::default()
    }
}

async fn open(pool: PgPool) -> Result<Arc<PgLedger>, Fails> {
    Ok(PgLedger::open(
        pool,
        Setup {
            policy: policy(),
            clock: Clock::from_fn(chrono::Utc::now),
            payers: &[
                (
                    AnyPayer::Ambient(AmbientPayer::named("work-recovery")),
                    DayCap::Unmetered,
                ),
                (AnyPayer::Ambient(no_money()), DayCap::Limited(Usd::ZERO)),
            ],
        },
    )
    .await?)
}

async fn connect(url: &str) -> Result<PgPool, Fails> {
    Ok(PgPoolOptions::new()
        .max_connections(10)
        .connect(url)
        .await?)
}

/// Waits until `count` sessions in this database are blocked on a lock, so an order below is forced, not a matter of luck.
async fn blocked(pool: &PgPool, count: i64) -> Result<(), Fails> {
    for _ in 0..2_000 {
        let waiting: i64 = sqlx::query_scalar(
            "SELECT count(*) FROM pg_stat_activity WHERE wait_event_type = 'Lock' AND datname = current_database()",
        )
        .fetch_one(pool)
        .await?;
        if waiting >= count {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    Err(format!("{count} sessions never blocked").into())
}

/// Holds the row of `work`'s root meter, which a reserve and a close both need after their authority check, so either
/// one stops here with its owner row already locked. A reserve takes its allowance first; a close takes no allowance lock.
async fn hold_the_money(
    pool: &PgPool,
    work: &WorkKey,
) -> Result<Transaction<'static, Postgres>, Fails> {
    let mut tx = pool.begin().await?;
    sqlx::query("SELECT 1 FROM budget.meter WHERE work_key = $1 FOR NO KEY UPDATE")
        .bind(work.uuid())
        .fetch_one(&mut *tx)
        .await?;
    Ok(tx)
}

/// One work under one allowance, with its owner row. The worker's token comes back so a test can take over by hand.
async fn named(
    ledger: &PgLedger,
    pool: &PgPool,
) -> Result<(Allowance, WorkKey, Uuid, PgOwners), Fails> {
    let money = AllowanceKey::of(&Search(Uuid::new_v4()));
    let allowance = ledger
        .allowance(Payer::named("work-recovery"), &money, Usd::dollars(10))
        .await?;
    let work = Uuid::new_v4();
    let token = Uuid::new_v4();
    sqlx::query(TAKE_OVER)
        .bind(work)
        .bind(token)
        .execute(pool)
        .await?;
    Ok((
        allowance,
        fresh_key(),
        token,
        PgOwners::new(pool.clone(), work),
    ))
}

/// Every order that matters, forced with real row locks.
async fn orders(ledger: &PgLedger, pool: &PgPool) -> Result<(), Fails> {
    println!("=== postgres: forced orders ===");
    let provider = Arc::new(AtomicUsize::new(0));

    // A takeover commits first: the purchase behind it meets the new owner.
    let (allowance, key, token, owners) = named(ledger, pool).await?;
    let work = allowance.work(&key, owners.worker(token)).await?;
    let spend = work.spend();
    let mut takeover = pool.begin().await?;
    sqlx::query(TAKE_OVER)
        .bind(owners.work)
        .bind(Uuid::new_v4())
        .execute(&mut *takeover)
        .await?;
    let purchase = {
        let (spend, provider) = (spend.clone(), provider.clone());
        tokio::spawn(async move { buy(&spend, Usd::cents(5), Usd::cents(5), &provider).await })
    };
    blocked(pool, 1).await?;
    let opening = {
        let (allowance, stale) = (allowance.clone(), owners.worker(token));
        tokio::spawn(async move { allowance.work(&key, stale).await.map(|_found| ()) })
    };
    blocked(pool, 2).await?;
    takeover.commit().await?;
    let refused = purchase.await?;
    check(
        "takeover first: the purchase is refused",
        stopped_by(&refused, lost),
    )?;
    check(
        "no provider was called",
        provider.load(Ordering::SeqCst) == 0,
    )?;
    check(
        "takeover first: attaching is refused",
        matches!(
            opening.await?,
            Err(WorkError::Authority(AuthorityFailed::Lost))
        ),
    )?;
    let closing = work.close().await;
    check(
        "takeover first: closing is refused",
        matches!(closing, Err(WorkError::Authority(AuthorityFailed::Lost))),
    )?;

    // A purchase commits first: the takeover waits behind it, and the call still goes out and is recorded.
    let (allowance, key, token, owners) = named(ledger, pool).await?;
    let work = allowance.work(&key, owners.worker(token)).await?;
    let money = hold_the_money(pool, &key).await?;
    let purchase = {
        let (spend, provider) = (work.spend(), provider.clone());
        tokio::spawn(async move { buy(&spend, Usd::cents(5), Usd::cents(5), &provider).await })
    };
    blocked(pool, 1).await?;
    let takeover = {
        let (pool, owner) = (pool.clone(), owners.work);
        tokio::spawn(async move {
            sqlx::query(TAKE_OVER)
                .bind(owner)
                .bind(Uuid::new_v4())
                .execute(&pool)
                .await
        })
    };
    blocked(pool, 2).await?;
    money.commit().await?;
    let bought = purchase.await?;
    check(
        "purchase first: it is admitted and its result comes back",
        bought.is_ok(),
    )?;
    takeover.await??;
    let refused = buy(&work.spend(), Usd::cents(5), Usd::cents(5), &provider).await;
    check(
        "the next purchase by that worker is refused",
        stopped_by(&refused, lost),
    )?;
    ledger.written().await?;
    let counted = ledger.spend(Scope::Cap(key)).await?.sum();
    check(
        "and the first one's receipt is counted",
        matches!(counted, Sum::Final { total, .. } if total == Usd::cents(5)),
    )?;

    // A purchase and a close by one worker: whichever holds the owner row first goes first.
    let (allowance, key, token, owners) = named(ledger, pool).await?;
    let work = Arc::new(allowance.work(&key, owners.worker(token)).await?);
    let money = hold_the_money(pool, &key).await?;
    let purchase = {
        let (spend, provider) = (work.spend(), provider.clone());
        tokio::spawn(async move { buy(&spend, Usd::cents(5), Usd::cents(5), &provider).await })
    };
    blocked(pool, 1).await?;
    let closing = {
        let work = work.clone();
        tokio::spawn(async move { work.close().await })
    };
    blocked(pool, 2).await?;
    money.commit().await?;
    check(
        "purchase before close: it is admitted and its result comes back",
        purchase.await?.is_ok(),
    )?;
    // The close may read before the receipt is written, so its own sum is either the stated cost or a bound around it.
    let closed = closing.await?;
    check(
        "the close counts it, stated or still held",
        match closed {
            Ok(Sum::Final { total, .. }) => total == Usd::cents(5),
            Ok(Sum::Open { ceiling, .. }) => ceiling.at_most() == Usd::cents(5),
            Err(_) => false,
        },
    )?;
    ledger.written().await?;
    let counted = ledger.spend(Scope::Cap(key)).await?.sum();
    check(
        "and its receipt lands on the closed scope",
        matches!(counted, Sum::Final { total, .. } if total == Usd::cents(5)),
    )?;

    let (allowance, key, token, owners) = named(ledger, pool).await?;
    let work = Arc::new(allowance.work(&key, owners.worker(token)).await?);
    let money = hold_the_money(pool, &key).await?;
    let closing = {
        let work = work.clone();
        tokio::spawn(async move { work.close().await })
    };
    blocked(pool, 1).await?;
    let purchase = {
        let (spend, provider) = (work.spend(), provider.clone());
        tokio::spawn(async move { buy(&spend, Usd::cents(5), Usd::cents(5), &provider).await })
    };
    blocked(pool, 2).await?;
    money.commit().await?;
    check("close before purchase: it closes", closing.await?.is_ok())?;
    check(
        "and the purchase meets a closed scope",
        matches!(
            purchase.await?,
            Err(PayError::Stopped(Stopped::Sealed { .. }))
        ),
    )?;
    Ok(())
}

/// What the table itself refuses, from code that knows nothing of named work, as an older binary's would.
async fn older_binary(ledger: &PgLedger, pool: &PgPool) -> Result<(), Fails> {
    println!("=== postgres: an older binary ===");
    let (allowance, key, token, owners) = named(ledger, pool).await?;
    let work = allowance.work(&key, owners.worker(token)).await?;
    let child = work.cap(&fresh_key(), Usd::cents(50)).await?;
    drop(child);

    let swept = sqlx::query(
        "UPDATE budget.meter SET state = 'sealed', sealed_reason = 'swept', sealed_at = now() WHERE work_key = $1",
    )
    .bind(key.uuid())
    .execute(pool)
    .await;
    check(
        "an old sweep of named work fails loudly in the table",
        swept.is_err(),
    )?;
    let opened_by: String = sqlx::query_scalar(
        "SELECT opened_by FROM budget.meter WHERE work_key = $1 AND state = 'open'",
    )
    .bind(key.uuid())
    .fetch_one(pool)
    .await?;
    check("and left it open", opened_by == "named")?;
    let retitled =
        sqlx::query("UPDATE budget.meter SET opened_by = 'callback' WHERE work_key = $1")
            .bind(key.uuid())
            .execute(pool)
            .await;
    check("a row's lifetime cannot be changed", retitled.is_err())?;
    let raised = sqlx::query("UPDATE budget.meter SET max_micro_usd = 1 WHERE parent = $1")
        .bind(key_meter(pool, &key).await?)
        .execute(pool)
        .await;
    check("nor can a child's first limit", raised.is_err())?;

    let old_key = fresh_key();
    let old_meter = Uuid::new_v4();
    let allowance_id: Uuid =
        sqlx::query_scalar("SELECT allowance FROM budget.meter WHERE work_key = $1")
            .bind(key.uuid())
            .fetch_one(pool)
            .await?;
    sqlx::query(
        "INSERT INTO budget.meter (meter, allowance, state, depth, work_key, opened_at) VALUES ($1, $2, 'open', 0, $3, now())",
    )
    .bind(old_meter)
    .bind(allowance_id)
    .bind(old_key.uuid())
    .execute(pool)
    .await?;
    let opened_by: String =
        sqlx::query_scalar("SELECT opened_by FROM budget.meter WHERE meter = $1")
            .bind(old_meter)
            .fetch_one(pool)
            .await?;
    check(
        "an old insert still makes a callback row",
        opened_by == "callback",
    )?;
    let swept = sqlx::query(
        "UPDATE budget.meter SET state = 'sealed', sealed_reason = 'swept', sealed_at = now() WHERE meter = $1",
    )
    .bind(old_meter)
    .execute(pool)
    .await;
    check("and an old sweep of it still works", swept.is_ok())
}

async fn key_meter(pool: &PgPool, key: &WorkKey) -> Result<Uuid, Fails> {
    Ok(
        sqlx::query_scalar("SELECT meter FROM budget.meter WHERE work_key = $1")
            .bind(key.uuid())
            .fetch_one(pool)
            .await?,
    )
}

/// A real failure on real Postgres: the table is not there for as long as this runs.
async fn save_fails_on_postgres(ledger: &PgLedger, pool: &PgPool) -> Result<(), Fails> {
    println!("=== postgres: a refusal that cannot be saved ===");
    let provider = Arc::new(AtomicUsize::new(0));
    let allowance = dayless(ledger).await?;
    let owners = PgOwners::new(pool.clone(), Uuid::new_v4());
    let work = allowance.work(&fresh_key(), owners.take_over().await?).await?;
    let spend = work.spend();

    sqlx::query("ALTER TABLE budget.day_refusal RENAME TO day_refusal_hidden")
        .execute(pool)
        .await?;
    let refused = buy(&spend, Usd::cents(1), Usd::cents(1), &provider).await;
    let (answer, ran) = start(&spend, Usd::cents(1)).await;
    let reading = work.daily_limit_refusal().await;
    sqlx::query("ALTER TABLE budget.day_refusal_hidden RENAME TO day_refusal")
        .execute(pool)
        .await?;

    check("a purchase whose save fails is a ledger fault, not money", ledger_down(&refused))?;
    check(
        "a start whose save fails is a ledger fault too",
        matches!(answer, Err(StartFailed::Ledger(_))) && !ran,
    )?;
    check("a read that fails is a fault, never \"nothing saved\"", reading.is_err())?;
    check(
        "memory stays empty, so no reader calls it a daily pause",
        spend.daily_limit_refusal().is_none(),
    )?;
    check("nothing was saved", work.daily_limit_refusal().await?.is_none())?;
    let refused = refusal_of(buy(&spend, Usd::cents(1), Usd::cents(1), &provider).await)?;
    check(
        "with the table back the same call is saved",
        work.daily_limit_refusal().await? == Some(refused)
            && spend.daily_limit_refusal() == Some(refused),
    )?;
    check("no provider was called in any of this", provider.load(Ordering::SeqCst) == 0)
}

/// Whether a statement was refused by a check, and by nothing else: a missing table or a lost connection proves no guard.
fn refused_by_a_check<T>(result: &Result<T, sqlx::Error>) -> bool {
    matches!(result, Err(sqlx::Error::Database(why)) if why.code().as_deref() == Some("23514"))
}

/// What the table itself refuses, and a read of a meter that is gone.
async fn refusal_rows(ledger: &PgLedger, pool: &PgPool) -> Result<(), Fails> {
    println!("=== postgres: the refusal table ===");
    const SAVE: &str = "INSERT INTO budget.day_refusal
        (root_meter, day, cap_micro_usd, settled_micro_usd, unconfirmed_micro_usd, asked_micro_usd)
        VALUES ($1, current_date, 0, 0, 0, 0)";
    let (allowance, key, token, owners) = named(ledger, pool).await?;
    let work = allowance.work(&key, owners.worker(token)).await?;
    drop(work.cap(&fresh_key(), Usd::cents(50)).await?);
    let child: Uuid = sqlx::query_scalar("SELECT meter FROM budget.meter WHERE parent = $1")
        .bind(key_meter(pool, &key).await?)
        .fetch_one(pool)
        .await?;
    let saved = sqlx::query(SAVE).bind(child).execute(pool).await;
    check("a row on a child is refused", refused_by_a_check(&saved))?;
    let callback_key = fresh_key();
    let _ended = allowance.with_work(&callback_key, async |_spend| ()).await?;
    let saved = sqlx::query(SAVE)
        .bind(key_meter(pool, &callback_key).await?)
        .execute(pool)
        .await;
    check("a row on a callback's root is refused", refused_by_a_check(&saved))?;

    let gone_key = fresh_key();
    let gone = allowance.work(&gone_key, owners.worker(token)).await?;
    sqlx::query("DELETE FROM budget.meter WHERE work_key = $1")
        .bind(gone_key.uuid())
        .execute(pool)
        .await?;
    check(
        "a meter that is gone is a fault, never \"nothing saved\"",
        gone.daily_limit_refusal().await.is_err(),
    )
}

/// Everything one killed worker needs, in the order it takes them on its command line.
struct KilledWorker {
    payer: Uuid,
    money: Uuid,
    root: Uuid,
    owner: Uuid,
    token: Uuid,
}

impl KilledWorker {
    fn parse(words: &[String]) -> Result<KilledWorker, Fails> {
        let [payer, money, root, owner, token] = words else {
            return Err("a worker takes five ids".into());
        };
        Ok(KilledWorker {
            payer: payer.parse()?,
            money: money.parse()?,
            root: root.parse()?,
            owner: owner.parse()?,
            token: token.parse()?,
        })
    }

    fn words(&self) -> [String; 5] {
        [self.payer, self.money, self.root, self.owner, self.token].map(|id| id.to_string())
    }
}

/// The worker, in its own process: refused through one door, saves a coarse ending as a library would, says what it heard, and
/// waits to be killed. It never writes a daily pause: that is the app's write that a crash loses.
async fn refused_worker(url: &str, door: &str, ids: &[String]) -> Result<(), Fails> {
    let ids = KilledWorker::parse(ids)?;
    let pool = connect(url).await?;
    let ledger = open(pool.clone()).await?;
    let payer = Payer::of(&Search(ids.payer));
    ledger.create_payer(payer, DayCap::Limited(Usd::dollars(1))).await?;
    let money = AllowanceKey::of(&Search(ids.money));
    let allowance = ledger.allowance(payer, &money, Usd::dollars(10)).await?;
    sqlx::query(TAKE_OVER)
        .bind(ids.owner)
        .bind(ids.token)
        .execute(&pool)
        .await?;
    let owners = PgOwners::new(pool.clone(), ids.owner);
    let work = allowance
        .work(&WorkKey::from(ids.root), owners.worker(ids.token))
        .await?;
    let spend = work.spend();
    let provider = Arc::new(AtomicUsize::new(0));
    if buy(&spend, Usd::cents(60), Usd::cents(60), &provider).await.is_err() {
        return Err("the first 60 cents did not fit".into());
    }
    ledger.written().await?;
    let heard = match door {
        "reserve" => refusal_of(buy(&spend, Usd::cents(50), Usd::cents(50), &provider).await)?,
        "start" => start_refusal_of(start(&spend, Usd::cents(50)).await.0)?,
        other => return Err(format!("no door called {other}").into()),
    };
    sqlx::query("INSERT INTO work_recovery_coarse (work, ending) VALUES ($1, 'left unread')")
        .bind(ids.owner)
        .execute(&pool)
        .await?;
    println!("{heard:?}");
    std::future::pending::<()>().await;
    Ok(())
}

/// Starts this program again as a worker, kills that process once it has been refused, and recovers from a new connection.
async fn killed(url: &str, door: &str) -> Result<(), Fails> {
    println!("=== postgres: the worker is killed after a refused {door} ===");
    let ids = KilledWorker {
        payer: Uuid::new_v4(),
        money: Uuid::new_v4(),
        root: Uuid::new_v4(),
        owner: Uuid::new_v4(),
        token: Uuid::new_v4(),
    };
    let mut worker = Command::new(std::env::current_exe()?)
        .args(["--worker", url, door])
        .args(ids.words())
        .stdout(Stdio::piped())
        .spawn()?;
    let out = worker.stdout.take().ok_or("the worker has no stdout")?;
    let heard = tokio::task::spawn_blocking(move || {
        let mut line = String::new();
        BufReader::new(out).read_line(&mut line).map(|_read| line)
    })
    .await??;
    worker.kill()?;
    let died = worker.wait()?;
    check("the worker was refused", heard.starts_with("Exhausted"))?;
    check("the worker was killed, it did not exit", died.code().is_none())?;

    let pool = connect(url).await?;
    let ledger = open(pool.clone()).await?;
    let coarse: Option<String> =
        sqlx::query_scalar("SELECT ending FROM work_recovery_coarse WHERE work = $1")
            .bind(ids.owner)
            .fetch_optional(&pool)
            .await?;
    check(
        "its coarse ending was saved, and it says nothing of why",
        coarse.as_deref() == Some("left unread"),
    )?;
    let owners = PgOwners::new(pool.clone(), ids.owner);
    let allowance = ledger
        .allowance(
            Payer::of(&Search(ids.payer)),
            &AllowanceKey::of(&Search(ids.money)),
            Usd::dollars(10),
        )
        .await?;
    let work = allowance
        .work(&WorkKey::from(ids.root), owners.take_over().await?)
        .await?;
    check(
        "no memory of it survives",
        work.spend().daily_limit_refusal().is_none(),
    )?;
    let recovered = work.daily_limit_refusal().await?;
    println!("  heard:     {}", heard.trim());
    println!("  recovered: {recovered:?}");
    check(
        "a new connection reads the exact refusal, every field",
        recovered.map(|refused| format!("{refused:?}")).as_deref() == Some(heard.trim()),
    )
}

async fn postgres(url: &str, fake: &FakeLedger) -> Result<(), Fails> {
    let pool = connect(url).await?;
    budget::pg::migrate(&pool).await?;
    sqlx::query(OWNERS_TABLE).execute(&pool).await?;
    sqlx::query(COARSE_TABLE).execute(&pool).await?;
    let first = open(pool.clone()).await?;
    let second = open(connect(url).await?).await?;
    let owners = PgOwners::new(pool.clone(), Uuid::new_v4());
    recovery("postgres", &*first, &*second, &owners).await?;

    println!("=== postgres: another ledger's authority ===");
    let allowance = first
        .allowance(
            Payer::named("work-recovery"),
            &AllowanceKey::of(&Search(Uuid::new_v4())),
            Usd::dollars(1),
        )
        .await?;
    let (from_a_fake, _control) = fake.authority();
    let refused = allowance.work(&fresh_key(), from_a_fake).await;
    check(
        "a fake's authority is refused here, never allowed through",
        matches!(
            refused,
            Err(WorkError::Authority(AuthorityFailed::CheckFailed { .. }))
        ),
    )?;

    orders(&first, &pool).await?;
    older_binary(&first, &pool).await?;
    let ambient = first.ambient(no_money(), CancelCheck::never());
    daily_limit("postgres", &*first, &*second, &owners, &ambient).await?;
    save_fails_on_postgres(&first, &pool).await?;
    refusal_rows(&first, &pool).await?;
    killed(url, "reserve").await?;
    killed(url, "start").await
}

#[tokio::main]
async fn main() -> Result<(), Fails> {
    let words: Vec<String> = std::env::args().collect();
    if let [_program, flag, url, door, ids @ ..] = words.as_slice() {
        if flag == "--worker" {
            return refused_worker(url, door, ids).await;
        }
    }
    let fake = FakeLedger::open().ambient_payer(no_money(), DayCap::Limited(Usd::ZERO));
    let owners = FakeOwners {
        fake: &fake,
        current: Mutex::new(None),
    };
    recovery("fake", &fake, &fake, &owners).await?;

    println!("=== fake: another ledger's authority ===");
    let other = FakeLedger::open();
    let (from_another, _control) = other.authority();
    let payer = Payer::named("work-recovery");
    fake.create_payer(payer, DayCap::Unmetered).await?;
    let allowance = fake
        .allowance(
            payer,
            &AllowanceKey::of(&Search(Uuid::new_v4())),
            Usd::dollars(1),
        )
        .await?;
    let refused = allowance.work(&fresh_key(), from_another).await;
    check(
        "another fake's authority is refused, never allowed through",
        matches!(
            refused,
            Err(WorkError::Authority(AuthorityFailed::CheckFailed { .. }))
        ),
    )?;

    let ambient = fake.ambient(no_money(), CancelCheck::never());
    daily_limit("fake", &fake, &fake, &owners, &ambient).await?;
    save_fails_on_fake(&fake).await?;

    if let Some(url) = std::env::args().nth(1) {
        postgres(&url, &fake).await?;
    }
    println!("every line held");
    Ok(())
}
