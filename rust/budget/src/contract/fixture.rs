//! The ledger under test, as the suite sees it: one fixture per check, never shared.

use std::future::Future;
use std::num::NonZeroU32;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{TimeZone, Utc};
use sqlx::{Connection, PgConnection, PgPool, Row};
use uuid::Uuid;

use crate::cap::{Allowance, CapLedger};
use crate::config::{CancelCheck, LedgerPolicy, Setup};
use crate::engine::{Engine, Route};
use crate::errors::{corrupt, AllowanceError, CapError, ReadError, Table, WalletError};
use crate::fakes::{FakeClock, FakeLedger, ScriptState, ScriptedEngine};
use crate::hub::{CapCount, Hub};
use crate::ids::{
    AllowanceId, AllowanceKey, AmbientPayer, AnyPayer, DayCap, MeterId, Payer, WorkKey,
};
use crate::pg::PgLedger;
use crate::reads::{
    Admin, Admission, Buckets, Counted, DayReads, Drift, OverrunRecord, Reads, ReplayLedger,
    Sweeps,
};
use crate::spend::{Admit, Spend};
use crate::usd::Usd;
use crate::wallet::{AuditWallet, SetAside, Line, WalletCoverage, Wallets};

use super::kit::{nz, within, Must, MustErr};

/// More than the sockets in use at once while a runtime is being killed: the dying task's one
/// statement plus the outbox's `settle_concurrency` (4).
const WARM_SOCKETS: u32 = 8;

/// A Postgres socket belongs to the runtime that opened it: once that runtime is gone, a query on
/// the socket never completes (the pool has no client-side statement timeout), or with the pool's
/// liveness ping holds the acquire until its timeout and ends `Unavailable`. The pool opens a
/// socket inside whoever acquires when no idle one exists, so a check that kills a runtime and goes
/// on using the pool must first make sure the doomed runtime never has to open one: this parks
/// `WARM_SOCKETS` idle sockets opened by the CALLER's runtime, which must outlive the check. What it
/// waits for is a pool state, not a duration. Needs a pool of at least `WARM_SOCKETS` connections.
pub async fn warm_pool(pool: &PgPool) {
    let held = futures_util::future::try_join_all((0..WARM_SOCKETS).map(|_| pool.acquire()))
        .await
        .must_with("warm the pool");
    drop(held);
    within("the warmed sockets to return to the pool", async {
        while pool.num_idle() < WARM_SOCKETS as usize {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Fake,
    Pg,
}

/// Reads by the ids the ledgers store. The public `Reads` names a cap by its key, and a NESTED cap
/// has none, so the suite reads nested caps' counters through this: crate-private, never the app's.
/// An id that is not there is the ledger lying, not a caller's mistake, so it is a `Bug`.
#[async_trait]
pub(super) trait ReadsById: Send + Sync {
    async fn spend_at(&self, of: Counted) -> Result<Buckets, ReadError>;
    async fn admission_at(&self, of: Counted) -> Result<Admission, ReadError>;
    async fn audit_at(&self, of: Counted) -> Result<Vec<Drift>, ReadError>;
    async fn overrun_at(&self, m: MeterId) -> Result<Option<OverrunRecord>, ReadError>;
}

fn absent(of: Counted) -> ReadError {
    ReadError::Ledger(corrupt(match of {
        Counted::Allowance(_) => Table::Allowance,
        Counted::Meter(_) => Table::Meter,
        Counted::PayerDay(..) => Table::Payer,
    }))
}

#[async_trait]
impl ReadsById for PgLedger {
    async fn spend_at(&self, of: Counted) -> Result<Buckets, ReadError> {
        self.spend_in(of, absent(of)).await
    }
    async fn admission_at(&self, of: Counted) -> Result<Admission, ReadError> {
        self.admission_in(of, absent(of)).await
    }
    async fn audit_at(&self, of: Counted) -> Result<Vec<Drift>, ReadError> {
        self.audit_in(of, absent(of)).await
    }
    async fn overrun_at(&self, m: MeterId) -> Result<Option<OverrunRecord>, ReadError> {
        self.overrun_in(m, absent(Counted::Meter(m))).await
    }
}

#[async_trait]
impl ReadsById for FakeLedger {
    async fn spend_at(&self, of: Counted) -> Result<Buckets, ReadError> {
        crate::util::lock(&self.core.state).spend(of, absent(of))
    }
    async fn admission_at(&self, of: Counted) -> Result<Admission, ReadError> {
        crate::util::lock(&self.core.state).admission(of, absent(of))
    }
    async fn audit_at(&self, of: Counted) -> Result<Vec<Drift>, ReadError> {
        crate::util::lock(&self.core.state).audit(of, absent(of))
    }
    async fn overrun_at(&self, m: MeterId) -> Result<Option<OverrunRecord>, ReadError> {
        crate::util::lock(&self.core.state).overrun(m, absent(Counted::Meter(m)))
    }
}

/// The set-aside, whole: what a caller's transaction carries on Postgres (`set_aside_in`, committed when it says `Now` and dropped when it does
/// not, as a door does), and what the fake does in one critical section. The fake has no transaction to share, so this is the one way a
/// check gets lines onto either ledger.
#[async_trait]
pub(super) trait SetsAside: Send + Sync {
    async fn set_aside(&self, p: Payer, lines: &[Line]) -> Result<SetAside, WalletError>;
}

#[async_trait]
impl SetsAside for PgLedger {
    async fn set_aside(&self, p: Payer, lines: &[Line]) -> Result<SetAside, WalletError> {
        let fault = |e| WalletError::Ledger(crate::pg::fault_for_suite(e));
        let mut tx = self.core.pool.begin().await.map_err(fault)?;
        let answer = self.set_aside_in(&mut tx, p, lines, WalletCoverage::OpenWallet).await?;
        if answer == SetAside::Now {
            tx.commit().await.map_err(fault)?;
        }
        Ok(answer)
    }
}

#[async_trait]
impl SetsAside for FakeLedger {
    async fn set_aside(&self, p: Payer, lines: &[Line]) -> Result<SetAside, WalletError> {
        FakeLedger::set_aside(self, p, lines)
    }
}

/// What the suite holds a ledger as: every app-side trait, and the reads by id.
pub(super) trait FullLedger:
    Admin + Sweeps + Reads + DayReads + ReplayLedger + ReadsById + Wallets + AuditWallet + SetsAside
{
}
impl<T: Admin + Sweeps + Reads + DayReads + ReplayLedger + ReadsById + Wallets + AuditWallet + SetsAside> FullLedger for T {}

type Laws =
    Box<dyn for<'a> Fn(&'a Fixture) -> Pin<Box<dyn Future<Output = ()> + 'a>> + Send + Sync>;

/// What differs between the two ledgers: how a payer is declared. Everything else goes through
/// `FullLedger`, `CapLedger` and the engine.
#[async_trait]
pub(super) trait Declarer: Send + Sync {
    async fn declare(&self, p: AnyPayer, cap: DayCap);
}

pub struct Fixture {
    kind: Kind,
    pub(super) ledger: Arc<dyn FullLedger>,
    pub(super) cap_ledger: Arc<dyn CapLedger + Send + Sync>,
    pub(super) engine: Arc<ScriptedEngine>,
    pub(super) st: Arc<ScriptState>,
    pub(super) hub: Arc<Hub>,
    pub(super) clock: FakeClock,
    pub(super) declarer: Arc<dyn Declarer>,
    pub(super) default_payer: AmbientPayer,
    laws: Laws,
    pub(super) pg: Option<PgParts>,
    pub(super) fake: Option<Arc<FakeLedger>>,
}

pub(super) struct PgParts {
    pub ledger: Arc<PgLedger>,
    pub pool: PgPool,
    pub scratch: PgScratch,
}

/// A throwaway database on the server named by `TEST_DATABASE_URL`, dropped by `close`.
#[derive(Clone)]
pub struct PgScratch {
    admin_url: String,
    pub name: String,
}

impl PgScratch {
    pub async fn create(base_url: &str) -> PgScratch {
        let name = format!("budget_t_{}", Uuid::new_v4().simple());
        let mut admin = PgConnection::connect(base_url)
            .await
            .must_with("connect to TEST_DATABASE_URL");
        sqlx::query(&format!("CREATE DATABASE {name}"))
            .execute(&mut admin)
            .await
            .must_with("create scratch database");
        PgScratch {
            admin_url: base_url.to_owned(),
            name,
        }
    }

    /// Another throwaway database on the same server, for a check that needs a database the fixture's is not: one budget has not been
    /// brought up on, or only in part.
    pub(super) async fn sibling(&self) -> PgScratch {
        PgScratch::create(&self.admin_url).await
    }

    pub fn url(&self) -> String {
        match self.admin_url.rsplit_once('/') {
            Some((head, _)) => format!("{head}/{}", self.name),
            None => unreachable!("a database url has a path"),
        }
    }

    pub async fn drop_db(&self) {
        let mut admin = PgConnection::connect(&self.admin_url)
            .await
            .must_with("connect");
        let r = sqlx::query(&format!(
            "DROP DATABASE IF EXISTS {} WITH (FORCE)",
            self.name
        ))
        .execute(&mut admin)
        .await;
        if let Err(e) = r {
            eprintln!("could not drop scratch database {}: {e}", self.name);
        }
    }
}

const NOON: (i32, u32, u32, u32) = (2026, 1, 1, 12);

pub fn noon() -> FakeClock {
    FakeClock::at(
        Utc.with_ymd_and_hms(NOON.0, NOON.1, NOON.2, NOON.3, 0, 0)
            .single()
            .must_with("valid"),
    )
}

/// One unit of money and one attempt at it, opened at the engine (no closure): a fresh capped
/// payer, its allowance, a root cap under it, and (when asked for a tighter number than the
/// allowance) a nested cap under that, which the unit's route then points at.
pub(super) struct Unit {
    pub payer: Payer,
    pub akey: AllowanceKey,
    pub aid: AllowanceId,
    pub key: WorkKey,
    pub root: MeterId,
    pub leaf: MeterId,
}

impl Unit {
    /// The route of the unit's calls: its leaf cap.
    pub(super) fn route(&self) -> Route {
        Route::Cap(self.leaf)
    }

    /// The cap the unit's calls go through (the root, or the nested cap under it).
    pub(super) fn meter(&self) -> MeterId {
        self.leaf
    }

    pub(super) fn allowance(&self) -> AllowanceId {
        self.aid
    }
}

impl Fixture {
    /// How long a read waits for the outbox before taking a parked row as it stands.
    pub(super) fn settle_wait(&self) -> std::time::Duration {
        match self.kind {
            Kind::Fake => std::time::Duration::from_millis(15),
            Kind::Pg => std::time::Duration::from_millis(300),
        }
    }

    pub fn kind(&self) -> Kind {
        self.kind
    }

    /// The laws, as assertions: L1, L2, L3, unconfirmed, the CHECK shapes, and `audit` clean.
    pub async fn laws(&self) {
        (self.laws)(self).await;
    }

    pub async fn close(self) {
        if let Some(pg) = self.pg {
            drop(self.ledger);
            drop(self.cap_ledger);
            drop(self.engine);
            drop(self.declarer);
            pg.pool.close().await;
            pg.scratch.drop_db().await;
        }
    }

    /// A fresh ambient payer declared at `cap`; the unique name keeps checks independent.
    pub(super) async fn ambient_payer(&self, cap: DayCap) -> AmbientPayer {
        let p = AmbientPayer::from_test_name(&format!("t-{}", Uuid::new_v4()));
        self.declarer.declare(AnyPayer::Ambient(p), cap).await;
        p
    }

    /// Declares a payer the CHECK derived from its own noun (`Payer::of`), not a random one.
    pub(super) async fn declare_capped(&self, p: Payer, cap: DayCap) {
        self.declarer.declare(AnyPayer::Capped(p), cap).await;
    }

    pub(super) async fn capped_payer(&self, cap: DayCap) -> Payer {
        let p = crate::fakes::test_payer();
        self.declarer.declare(AnyPayer::Capped(p), cap).await;
        p
    }

    /// A spend over the scripted engine, ambient on `p`.
    pub(super) fn ambient_spend(&self, p: AmbientPayer, cancel: CancelCheck) -> Spend {
        Spend::new(
            self.engine.clone(),
            Route::Ambient(p),
            cancel,
            self.hub.clone(),
            Vec::new(),
            Admit::Plain,
        )
    }

    /// The default ambient payer, Unmetered.
    pub(super) fn spend(&self) -> Spend {
        self.ambient_spend(self.default_payer, CancelCheck::never())
    }

    /// A capped Spend on `meter` over the scripted engine, never cancelled and never sealed by a
    /// closure: the suite seals it by hand when it wants to.
    pub(super) fn cap_spend(&self, meter: MeterId) -> Spend {
        Spend::new(
            self.engine.clone(),
            Route::Cap(meter),
            CancelCheck::never(),
            self.hub.clone(),
            vec![Arc::new(CapCount::for_meter(meter))],
            Admit::Plain,
        )
    }

    pub(super) fn unit_spend(&self, u: &Unit) -> Spend {
        self.cap_spend(u.leaf)
    }

    /// An `Allowance` handle over the scripted engine, so faults can be injected into its opens
    /// and seals. `Err` is the engine's own refusal.
    pub(super) async fn allowance(
        &self,
        payer: Payer,
        akey: &AllowanceKey,
        cap: Usd,
    ) -> Result<Allowance, AllowanceError> {
        let id = self.engine.open_allowance(payer, akey, cap).await?;
        Ok(Allowance::new(self.engine.clone(), self.hub.clone(), id))
    }

    /// A soft-allocation `Allowance` handle over the scripted engine, so faults can be injected
    /// into its reserves, settles, voids, opens and seals on both Fake and Postgres.
    pub(super) async fn allocation(
        &self,
        payer: Payer,
        akey: &AllowanceKey,
        amount: Usd,
    ) -> Result<Allowance, AllowanceError> {
        let id = self.engine.open_allocation(payer, akey, amount).await?;
        Ok(Allowance::new(self.engine.clone(), self.hub.clone(), id))
    }

    /// An authority that always passes, for checks that need `Allowance::work` without a real
    /// worker.
    pub(super) fn suite_authority(&self) -> crate::authority::Authority {
        match self.kind {
            Kind::Fake => self.fake().authority().0,
            Kind::Pg => crate::pg::authority(Arc::new(SuiteAuthority)),
        }
    }

    /// A new unit of money: a fresh capped payer (Unmetered day), its allowance and one root cap.
    /// A `meter_max` below the allowance cap puts the unit's route on a nested cap of that max (a
    /// sub-cap can never exceed its parent, so a larger one just means "the allowance bounds it").
    pub(super) async fn unit(&self, allowance_cap: Usd, meter_max: Usd) -> Unit {
        let payer = self.capped_payer(DayCap::Unmetered).await;
        self.unit_for(payer, allowance_cap, meter_max).await
    }

    pub(super) async fn unit_for(&self, payer: Payer, allowance_cap: Usd, meter_max: Usd) -> Unit {
        let akey = crate::fakes::test_allowance_key();
        self.allowance(payer, &akey, allowance_cap).await.must();
        let key = WorkKey::from(Uuid::new_v4());
        let root = self.engine.open_cap(akey.allowance(), &key).await.must();
        let leaf = if meter_max < allowance_cap {
            self.engine.open_nested(root, meter_max, None).await.must()
        } else {
            root
        };
        Unit {
            payer,
            aid: akey.allowance(),
            akey,
            key,
            root,
            leaf,
        }
    }

    /// Another attempt at the same allowance: a new root cap under a fresh key.
    pub(super) async fn another_attempt(&self, u: &Unit) -> (WorkKey, MeterId) {
        let key = WorkKey::from(Uuid::new_v4());
        let meter = self.engine.open_cap(u.aid, &key).await.must();
        (key, meter)
    }

    /// The engine's refusal of opening `key` under `u`'s allowance.
    pub(super) async fn open_cap_err(&self, u: &Unit, key: &WorkKey) -> CapError {
        self.engine.open_cap(u.aid, key).await.must_err()
    }

    pub(super) async fn flush(&self) {
        self.hub
            .flush(Duration::from_secs(30))
            .await
            .must_with("flush did not drain");
    }

    /// The set-aside, whole (see `SetsAside`): the one way a check puts lines on either ledger.
    pub(super) async fn set_aside_of(&self, p: Payer, lines: &[Line]) -> Result<SetAside, WalletError> {
        self.ledger.set_aside(p, lines).await
    }

    /// Everything the fixture's ledger holds: for a quick dump when a check fails.
    pub(super) fn fake(&self) -> &FakeLedger {
        self.fake
            .as_deref()
            .must_with("a fake-only check ran on another ledger")
    }

    /// See `warm_pool`. A fake has no sockets.
    pub(super) async fn warm_sockets(&self) {
        if let Some(pg) = &self.pg {
            warm_pool(&pg.pool).await;
        }
    }

    pub(super) fn pg(&self) -> &PgParts {
        self.pg
            .as_ref()
            .must_with("a pg-only check ran on another ledger")
    }

    pub(super) fn engine(&self) -> Arc<dyn Engine> {
        self.engine.clone()
    }
}

// ---- the fake ----------------------------------------------------------------------------------

struct FakeDeclarer {
    fake: Arc<FakeLedger>,
}

#[async_trait]
impl Declarer for FakeDeclarer {
    async fn declare(&self, p: AnyPayer, cap: DayCap) {
        self.fake.declare(p, cap);
    }
}

/// A fresh `FakeLedger` on the fixed clock, with the default Unmetered ambient payer.
pub async fn fake_fixture() -> Fixture {
    let fake = Arc::new(
        FakeLedger::open()
            .seal_wait(FAKE_SEAL_WAIT_MS)
            .room_overshoot(Usd::from_knob(SUITE_OVERSHOOT_MICRO_USD)),
    );
    let default_payer = fake.default_payer();
    Fixture {
        kind: Kind::Fake,
        ledger: fake.clone(),
        cap_ledger: fake.clone(),
        engine: fake.scripted.clone(),
        st: fake.scripted.st.clone(),
        hub: fake.hub.clone(),
        clock: fake.clock().clone(),
        declarer: Arc::new(FakeDeclarer { fake: fake.clone() }),
        default_payer,
        laws: Box::new(|fx| {
            Box::pin(async move {
                fx.flush().await;
                fx.fake().assert_consistent();
            })
        }),
        pg: None,
        fake: Some(fake),
    }
}

// ---- postgres -----------------------------------------------------------------------------------

struct PgDeclarer {
    ledger: Arc<PgLedger>,
}

#[async_trait]
impl Declarer for PgDeclarer {
    async fn declare(&self, p: AnyPayer, cap: DayCap) {
        crate::pg::declare_payer(&self.ledger.core(), p, cap)
            .await
            .must_with("declare payer");
    }
}

/// How long a cap's end waits for its own in-flight calls under the suite: long enough for a gated
/// call the check releases at once, short enough for a check that holds the gate shut.
pub(super) const SUITE_SEAL_WAIT_MS: NonZeroU32 = nz(300);
/// The fake's settle is in-memory, so its suite waits tens of milliseconds, not hundreds: a wait only
/// ever runs out when a call is deliberately parked.
pub(super) const FAKE_SEAL_WAIT_MS: NonZeroU32 = nz(25);

/// The overshoot both ledgers run under in the suite, so one check says the same thing on each: small beside the caps the checks use
/// (a thousand and up), so the overshoot is easy to tell from the limit.
pub(super) const SUITE_OVERSHOOT_MICRO_USD: NonZeroU32 = nz(250);

/// The policy the suite runs Postgres under: fast retries, small pool.
pub(super) fn suite_policy() -> LedgerPolicy {
    LedgerPolicy {
        settle_concurrency: nz(4),
        reserve_lock_timeout_ms: nz(2_000),
        settle_lock_timeout_ms: nz(5_000),
        seal_wait_ms: SUITE_SEAL_WAIT_MS,
        retry_initial_ms: nz(2),
        retry_max_ms: nz(20),
        room_overshoot_micro_usd: SUITE_OVERSHOOT_MICRO_USD,
    }
}

/// A fresh scratch database, budget's tables brought up, a `PgLedger` opened on it.
pub async fn pg_fixture(base_url: &str) -> Fixture {
    let scratch = PgScratch::create(base_url).await;
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(12)
        .acquire_timeout(Duration::from_secs(10))
        .connect(&scratch.url())
        .await
        .must_with("connect to the scratch database");
    crate::pg::migrate(&pool)
        .await
        .must_with("bring budget's tables up");
    let clock = noon();
    let default_payer = AmbientPayer::named("suite-default");
    let ledger = PgLedger::open(
        pool.clone(),
        Setup {
            policy: suite_policy(),
            clock: clock.clock(),
            payers: &[(AnyPayer::Ambient(default_payer), DayCap::Unmetered)],
        },
    )
    .await
    .must_with("open");
    let st = Arc::new(ScriptState::default());
    let engine = Arc::new(ScriptedEngine {
        inner: ledger.engine(),
        st: st.clone(),
    });
    Fixture {
        kind: Kind::Pg,
        ledger: ledger.clone(),
        cap_ledger: ledger.clone(),
        engine: engine.clone(),
        st,
        hub: ledger.hub(),
        clock,
        declarer: Arc::new(PgDeclarer {
            ledger: ledger.clone(),
        }),
        default_payer,
        laws: Box::new(|fx| Box::pin(pg_laws(fx))),
        pg: Some(PgParts {
            ledger,
            pool,
            scratch,
        }),
        fake: None,
    }
}

/// The money laws as SQL over the tables; any row is a violation. A meter's counters cover its
/// whole family (itself and every cap below it).
async fn pg_laws(fx: &Fixture) {
    fx.flush().await;
    let pool = &fx.pg().pool;
    const FAMILY: &str = "WITH RECURSIVE fam(root, meter) AS (
            SELECT meter, meter FROM budget.meter
            UNION ALL SELECT f.root, m.meter FROM fam f JOIN budget.meter m ON m.parent = f.meter)";
    let family_counted = format!(
        "{FAMILY} SELECT m.meter::text FROM budget.meter m WHERE
           m.spent_micro_usd <> (SELECT coalesce(sum(r.counted_micro_usd),0) FROM fam JOIN budget.reservation_charge r ON r.meter = fam.meter WHERE fam.root = m.meter)
        OR m.unconfirmed_micro_usd <> (SELECT coalesce(sum(r.unconfirmed_micro_usd),0) FROM fam JOIN budget.reservation_charge r ON r.meter = fam.meter WHERE fam.root = m.meter)"
    );
    // L3 holds the allowance up to the overshoot of a started job and no further: it is the policy's number, the one the ledger was opened
    // with. A nested cap is held at its max (plus its family's overrun): a run's own cap is a hard cap for a started job too.
    let past = SUITE_OVERSHOOT_MICRO_USD.get();
    let family_l3 = format!(
        "{FAMILY} SELECT m.meter::text FROM budget.meter m WHERE m.max_micro_usd IS NOT NULL AND m.spent_micro_usd >
           m.max_micro_usd + (SELECT coalesce(sum(x.overrun_micro_usd),0) FROM fam JOIN budget.meter x ON x.meter = fam.meter WHERE fam.root = m.meter)"
    );
    // Soft allocations are advisory: spending past target is by design. Counter conservation
    // (allowance counters = sum(rows)) already holds for every allowance including soft.
    let allowance_l3 = format!(
        "SELECT a.allowance::text FROM budget.allowance a WHERE NOT a.is_soft AND a.spent_micro_usd >
           (SELECT max_micro_usd FROM budget.allowance_cap c WHERE c.allowance = a.allowance)
           + {past} + (SELECT coalesce(sum(overrun_micro_usd),0) FROM budget.meter m WHERE m.allowance = a.allowance)"
    );
    let laws: [(&str, &str); 7] = [
        ("L1 settled_at null iff open", "SELECT id::text FROM budget.reservation WHERE (settled_at IS NULL) <> (charge IS NULL)"),
        (
            "L2 payer_day counters = sum(unsharded rows)",
            "SELECT d.payer::text FROM budget.payer_day d WHERE
               d.spent_micro_usd <> (SELECT coalesce(sum(rc.counted_micro_usd),0) FROM budget.reservation_charge rc JOIN budget.reservation r ON r.id = rc.id WHERE rc.payer = d.payer AND rc.day = d.day AND r.day_shard IS NULL)
            OR d.unconfirmed_micro_usd <> (SELECT coalesce(sum(rc.unconfirmed_micro_usd),0) FROM budget.reservation_charge rc JOIN budget.reservation r ON r.id = rc.id WHERE rc.payer = d.payer AND rc.day = d.day AND r.day_shard IS NULL)",
        ),
        (
            "L2 payer_day_shard counters = sum(sharded rows)",
            "SELECT s.payer::text FROM budget.payer_day_shard s WHERE
               s.spent_micro_usd <> (SELECT coalesce(sum(rc.counted_micro_usd),0) FROM budget.reservation_charge rc JOIN budget.reservation r ON r.id = rc.id WHERE rc.payer = s.payer AND rc.day = s.day AND r.day_shard = s.shard)
            OR s.unconfirmed_micro_usd <> (SELECT coalesce(sum(rc.unconfirmed_micro_usd),0) FROM budget.reservation_charge rc JOIN budget.reservation r ON r.id = rc.id WHERE rc.payer = s.payer AND rc.day = s.day AND r.day_shard = s.shard)",
        ),
        (
            "allowance counters = sum(rows)",
            "SELECT a.allowance::text FROM budget.allowance a WHERE
               a.spent_micro_usd <> (SELECT coalesce(sum(counted_micro_usd),0) FROM budget.reservation_charge r WHERE r.allowance = a.allowance)
            OR a.unconfirmed_micro_usd <> (SELECT coalesce(sum(unconfirmed_micro_usd),0) FROM budget.reservation_charge r WHERE r.allowance = a.allowance)",
        ),
        ("meter counters = sum(rows of the family)", family_counted.as_str()),
        ("L3 meter counted <= max + overrun of the family", family_l3.as_str()),
        ("L3 allowance counted <= cap + overshoot + overrun", allowance_l3.as_str()),
    ];
    for (name, sql) in laws {
        let rows = sqlx::query(sql)
            .fetch_all(pool)
            .await
            .must_with("law query");
        assert!(
            rows.is_empty(),
            "law violated: {name}: {:?}",
            rows.iter()
                .map(|r| r.get::<String, _>(0))
                .collect::<Vec<_>>()
        );
    }
}

struct SuiteAuthority;

#[async_trait]
impl crate::pg::PurchaseAuthority for SuiteAuthority {
    async fn check_in(
        &self,
        _tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
    ) -> Result<(), crate::errors::AuthorityFailed> {
        Ok(())
    }
}

/// A ledger over the same database whose pool has been closed: every read is a fault.
pub(super) async fn dead_pg_ledger(fx: &Fixture) -> Arc<PgLedger> {
    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(4)
        .acquire_timeout(Duration::from_millis(500))
        .connect(&fx.pg().scratch.url())
        .await
        .must_with("connect");
    let mut policy = suite_policy();
    policy.settle_concurrency = nz(1);
    let ledger = PgLedger::open(
        pool.clone(),
        Setup {
            policy,
            clock: fx.clock.clock(),
            payers: &[],
        },
    )
    .await
    .must_with("open");
    pool.close().await;
    ledger
}
