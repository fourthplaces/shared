//! `budget::fakes` (feature `fakes`, DEV-dependency only): an in-memory ledger that runs the same
//! engine code path as Postgres, a controllable clock, and scripted faults. A consumer's tests
//! need only the first block of the API (contract J8).

mod script;
mod state;

use std::num::NonZeroU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, TimeZone, Utc};
use uuid::Uuid;

use crate::authority::{Authority, Kind};
use crate::cap::{Allowance, CapLedger};
use crate::config::{Backoff, CancelCheck, Clock};
use crate::engine::{
    Actual, Attempt, Delivery, Ended, Engine, Fit, Weighed, NotSent, Reserve, ReserveError, Returned,
    Route, SealedRead, SettleError, Settlement, Ticket, Voided,
};
use crate::errors::{
    AllowanceError, CapError, Exhausted, LedgerFault, LifecycleError, NestError, ReadError, ReplayError,
    SetupError, WalletError, WorkError,
};
use crate::hub::{CapCount, Hub};
use crate::ids::{
    AllowanceId, AllowanceKey, AmbientPayer, AnyPayer, Cap, DayCap, IdemKey, LineId, MeterId, PaidRef,
    Payer, ReplayId, ReservationId, WorkKey,
};
use crate::reads::{
    Abandon, AbandonedSweep, Admin, Admission, Applied, Buckets, Charge, DayReads, Drift, Granted,
    OverrunRecord, Page, Reads, ReplayLedger, ReplayTo, Room, Scope, StaleMeters, Sweeps, Today,
};
use crate::spend::{Admit, Spend};
use crate::usd::{Hold, HoldKind, Price, Usd};
use crate::util::lock;
#[cfg(feature = "contract-suite")]
use crate::wallet::{SetAside, WalletDrift};
use crate::wallet::{
    DailyTotal, BillOptions, Billing, ActivityPage, ActivityOptions, LineState, ToppedUp, TopUp,
    WalletNow, Wallets,
};

pub use script::{Call, Op, Script};
pub use state::{ReservationRow, StoredCharge, StoredEnded};

use script::Gate;
pub(crate) use script::{ScriptState, ScriptedEngine};
pub(crate) use state::AuthorityId;
use state::State;

/// A controllable clock: the only way a fake gets its time.
#[derive(Clone)]
pub struct FakeClock(Arc<Mutex<DateTime<Utc>>>);

impl FakeClock {
    pub fn at(t: DateTime<Utc>) -> Self {
        FakeClock(Arc::new(Mutex::new(t)))
    }

    pub fn advance(&self, d: Duration) {
        let step = match chrono::Duration::from_std(d) {
            Ok(step) => step,
            Err(e) => panic!("FakeClock::advance({d:?}) is out of range: {e}"),
        };
        *lock(&self.0) += step;
    }

    pub fn now(&self) -> DateTime<Utc> {
        *lock(&self.0)
    }

    /// A `Clock` driven by this handle, so a mock world can drive budget from one place.
    pub fn clock(&self) -> Clock {
        let me = self.clone();
        Clock::from_fn(move || me.now())
    }
}

impl std::fmt::Debug for FakeClock {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "FakeClock({})", self.now())
    }
}

/// Dev-only stand-in for "a key your row holds since birth": a fresh random key per call.
pub fn test_key() -> ReservationId {
    ReservationId::for_new_row()
}

/// Dev-only: a fresh random payer. A real app maps a stored noun (`Payer::of`); a test needs a new
/// one per case, which is the one place a random uuid is the right input.
pub fn test_payer() -> Payer {
    Payer::from_test_uuid(Uuid::new_v4())
}

/// Dev-only: a fresh random unit of money (`AllowanceKey::of` is the real constructor).
pub fn test_allowance_key() -> AllowanceKey {
    AllowanceKey::from_test_uuid(Uuid::new_v4())
}

/// Dev-only: a fresh random grant key (`IdemKey::of` is the real constructor).
pub fn test_idem_key() -> IdemKey {
    IdemKey::from_test_uuid(Uuid::new_v4())
}

/// Dev-only: reads a price constant back out for an assertion. Not at the root, so no organ can
/// build a "stated" cost from a price.
pub fn usd_of(p: Price) -> Usd {
    p.usd()
}

/// Six variants, each builds the real state that refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Refusal {
    PayerDay,
    Allowance,
    Meter,
    Overrun,
    Sealed,
    Cancelled,
}

/// The Actual each earlier outcome settles with, and the `Prior` a later `pay_once` reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Seeded {
    /// `Stated{cost, Received, Ok}` -> `Billed(cost)` (cost may be ZERO = free)
    OkReceived(Usd),
    /// `Stated{cost, Unreceived, Ok}` -> `Undecided(Unclaimed(cost))`
    OkDropped(Usd),
    /// `Unknown{Returned(Ok)}` -> `Undecided(Unknown{bound})`
    OkUnknown,
    /// `Stated{0, Received, Err}` -> `Voided{retry_under}`
    ErrFree,
    /// `Stated{cost, Received, Err}` -> `Undecided(Failed(Billed(cost)))`
    ErrStated(Usd),
    /// `Unknown{Returned(Err)}` -> `Undecided(Failed(Unknown{bound}))`
    ErrUnknown,
    /// Reserved, never settled -> `Undecided(InFlight)`
    Open,
    /// Reserved then voided by its own attempt -> `Voided{retry_under}`
    Voided,
}

pub(crate) struct FakeCore {
    pub(crate) state: Mutex<State>,
    pub(crate) clock: Clock,
}

impl FakeCore {
    fn now(&self) -> DateTime<Utc> {
        self.clock.now()
    }
}

#[async_trait]
impl Engine for FakeCore {
    async fn reserve(
        &self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        attempt: &Attempt,
        weighed: Weighed,
        authority: Option<&Authority>,
    ) -> Result<Reserve, ReserveError> {
        let a = NotSent::by_attempt(attempt).attempt();
        let mut state = lock(&self.state);
        if let Some(authority) = authority {
            if let Err(failed) = state.authority_holds(authority) {
                return Ok(Reserve::NoAuthority(failed));
            }
        }
        state.reserve(id, hold, route, a, self.now(), weighed)
    }

    async fn room_for(&self, hold: Hold, route: &Route) -> Result<Fit, ReserveError> {
        lock(&self.state).room_for(hold, route, self.now())
    }

    async fn keep_daily_limit_refusal(
        &self,
        meter: MeterId,
        refused: Exhausted,
    ) -> Result<(), LedgerFault> {
        lock(&self.state).keep_daily_limit_refusal(meter, refused)
    }

    async fn reservation_ids(&self, meter: MeterId) -> Result<Option<Vec<ReservationId>>, LedgerFault> {
        Ok(lock(&self.state).reservation_ids(meter))
    }

    async fn daily_limit_refusal(&self, meter: MeterId) -> Result<Option<Exhausted>, LedgerFault> {
        lock(&self.state).daily_limit_refusal(meter)
    }

    async fn settle(&self, t: &Ticket, actual: Actual) -> Result<Settlement, SettleError> {
        lock(&self.state).settle(t, actual, self.now())
    }

    async fn void(
        &self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        proof: NotSent,
    ) -> Result<Voided, LedgerFault> {
        lock(&self.state).void(id, hold, route, proof, self.now())
    }

    async fn open_allowance(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        cap: Usd,
    ) -> Result<AllowanceId, AllowanceError> {
        lock(&self.state).open_allowance(payer, key, cap)
    }

    async fn open_allocation(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
    ) -> Result<AllowanceId, AllowanceError> {
        lock(&self.state).open_allocation(payer, key, amount)
    }

    async fn should_wind_down(&self, meter: MeterId) -> Result<bool, LedgerFault> {
        lock(&self.state).should_wind_down(meter)
    }

    async fn open_cap(&self, allowance: AllowanceId, key: &WorkKey) -> Result<MeterId, CapError> {
        lock(&self.state).open_cap(allowance, key)
    }

    async fn open_nested(
        &self,
        parent: MeterId,
        cap: Usd,
        authority: Option<&Authority>,
    ) -> Result<MeterId, NestError> {
        let mut state = lock(&self.state);
        if let Some(authority) = authority {
            state.authority_holds(authority).map_err(NestError::Authority)?;
        }
        state.open_nested(parent, cap)
    }

    async fn open_work(
        &self,
        allowance: AllowanceId,
        key: &WorkKey,
        authority: &Authority,
    ) -> Result<MeterId, WorkError> {
        let mut state = lock(&self.state);
        state.authority_holds(authority).map_err(WorkError::Authority)?;
        state.open_work(allowance, key)
    }

    async fn open_named_cap(
        &self,
        parent: MeterId,
        key: &WorkKey,
        limit: Usd,
        authority: &Authority,
    ) -> Result<MeterId, WorkError> {
        let mut state = lock(&self.state);
        state.authority_holds(authority).map_err(WorkError::Authority)?;
        state.open_named_cap(parent, key, limit)
    }

    async fn close_work(
        &self,
        meter: MeterId,
        authority: &Authority,
    ) -> Result<SealedRead, WorkError> {
        let mut state = lock(&self.state);
        state.authority_holds(authority).map_err(WorkError::Authority)?;
        Ok(state.seal(meter)?)
    }

    async fn seal(&self, meter: MeterId) -> Result<SealedRead, LedgerFault> {
        lock(&self.state).seal(meter)
    }
}

/// A test's switch for one fake [`Authority`]. It stands for no real lease: it says only whether this ledger's next
/// check passes.
pub struct AuthorityControl {
    core: Arc<FakeCore>,
    id: AuthorityId,
}

impl AuthorityControl {
    /// From now on this worker no longer owns its work.
    pub fn lose(&self) {
        lock(&self.core.state).lose_authority(self.id);
    }

    /// From now on the check itself fails, with these words.
    pub fn fail(&self, reason: &str) {
        lock(&self.core.state).fail_authority(self.id, reason);
    }
}

pub struct FakeLedger {
    pub(crate) core: Arc<FakeCore>,
    pub(crate) scripted: Arc<ScriptedEngine>,
    pub(crate) hub: Arc<Hub>,
    clock: FakeClock,
    /// What `hub` was built with, kept so changing one knob (`seal_wait`, `room_overshoot`) rebuilds the hub with the other as it was.
    seal_wait: Duration,
    overshoot: Usd,
    /// The default ambient payer `open` and `capped` declare.
    payer: AmbientPayer,
}

impl std::fmt::Debug for FakeLedger {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("FakeLedger(..)")
    }
}

/// The fake settles fast: a scripted failure is retried within a few milliseconds.
const FAKE_BACKOFF: Backoff = Backoff::from_millis(1, 8);

/// How long a fake attempt's end waits for its own in-flight calls unless a test sets it.
const FAKE_SEAL_WAIT: Duration = Duration::from_millis(2_000);

/// A fake has no overshoot unless a test gives it one: a started job is cut at the limit itself, so a test that does not care about
/// the overshoot sees the limits it set. The real ledger cannot be told zero (`LedgerPolicy::room_overshoot_micro_usd` is a `NonZeroU32`):
/// an app states its number.
const FAKE_OVERSHOOT: Usd = Usd::ZERO;

/// A fixed noon, so a midnight test advances the clock on purpose.
fn noon() -> DateTime<Utc> {
    match Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).single() {
        Some(t) => t,
        None => unreachable!("2026-01-01T12:00:00Z is a valid instant"),
    }
}

/// Builds the hub a fake runs on; the OS refusing a thread is the one failure, and a fake cannot
/// carry on without its outbox.
fn fake_hub(clock: &FakeClock, seal_wait: Duration, overshoot: Usd) -> Arc<Hub> {
    match Hub::start(FAKE_BACKOFF, seal_wait, overshoot, clock.clock()) {
        Ok(hub) => hub,
        Err(e) => panic!("the OS gave the fake no outbox thread: {e}"),
    }
}

impl FakeLedger {
    /// Sync. One Unmetered ambient payer on a fixed clock: 2026-01-01T12:00:00Z (noon, so a
    /// midnight test advances it on purpose). Starts its own outbox thread: needs no runtime.
    pub fn open() -> Self {
        Self::with_default_payer(DayCap::Unmetered)
    }

    /// The same payer with `Limited(day_cap)`.
    pub fn capped(day_cap: Usd) -> Self {
        Self::with_default_payer(DayCap::Limited(day_cap))
    }

    fn with_default_payer(cap: DayCap) -> Self {
        let fake = Self::new(FakeClock::at(noon()));
        let payer = fake.payer;
        fake.ambient_payer(payer, cap)
    }

    /// Lower level, for tests that build payers, allowances and attempts themselves.
    pub fn new(clock: FakeClock) -> Self {
        let core = Arc::new(FakeCore {
            state: Mutex::new(State::default()),
            clock: clock.clock(),
        });
        let hub = fake_hub(&clock, FAKE_SEAL_WAIT, FAKE_OVERSHOOT);
        let scripted = Arc::new(ScriptedEngine {
            inner: core.clone(),
            st: Arc::new(ScriptState::default()),
        });
        FakeLedger {
            core,
            scripted,
            hub,
            clock,
            seal_wait: FAKE_SEAL_WAIT,
            overshoot: FAKE_OVERSHOOT,
            payer: AmbientPayer::named("fake-default"),
        }
    }

    /// How long an attempt's end waits for its own in-flight calls before it seals.
    pub fn seal_wait(mut self, ms: NonZeroU32) -> Self {
        self.seal_wait = Duration::from_millis(u64::from(ms.get()));
        self.hub = fake_hub(&self.clock, self.seal_wait, self.overshoot);
        self
    }

    /// The most a call inside `Spend::with_room` may pass the allowance's limit by (a nested cap takes none):
    /// the fake's `LedgerPolicy::room_overshoot_micro_usd`. A fake
    /// starts at zero, so a started job is cut at the limit itself until a test lends it more. Set it before handing out any Spend:
    /// it rebuilds the ledger's hub, and a Spend made earlier keeps the old one.
    pub fn room_overshoot(mut self, most: Usd) -> Self {
        self.overshoot = most;
        self.hub = fake_hub(&self.clock, self.seal_wait, self.overshoot);
        self
    }

    pub fn capped_payer(self, p: Payer, cap: DayCap) -> Self {
        lock(&self.core.state).declare_payer(AnyPayer::Capped(p), cap);
        self
    }

    pub fn ambient_payer(self, p: AmbientPayer, cap: DayCap) -> Self {
        lock(&self.core.state).declare_payer(AnyPayer::Ambient(p), cap);
        self
    }

    /// Declares a payer at runtime (the contract suite's way to get a fresh one).
    #[cfg(feature = "contract-suite")]
    pub(crate) fn declare(&self, p: AnyPayer, cap: DayCap) {
        lock(&self.core.state).declare_payer(p, cap);
    }

    /// Sets lines aside, as `PgLedger::set_aside_in` does in a caller's transaction. The fake has no transaction to share, so the verb
    /// is the suite's alone: a consumer's test that needs a line to finish uses Postgres, where the set-aside exists.
    #[cfg(feature = "contract-suite")]
    pub(crate) fn set_aside(
        &self,
        p: Payer,
        lines: &[crate::wallet::Line],
    ) -> Result<SetAside, WalletError> {
        let now = self.core.now();
        lock(&self.core.state).set_aside(p, lines, now)
    }

    #[cfg(feature = "contract-suite")]
    pub(crate) fn payer_day_rows(&self) -> usize {
        lock(&self.core.state).payer_day_rows()
    }

    #[cfg(feature = "contract-suite")]
    pub(crate) fn default_payer(&self) -> AmbientPayer {
        self.payer
    }

    pub fn clock(&self) -> &FakeClock {
        &self.clock
    }

    /// A new worker's authority on THIS ledger, and the switch that ends it. On any other ledger it is refused.
    pub fn authority(&self) -> (Authority, AuthorityControl) {
        let id = AuthorityId::mint();
        lock(&self.core.state).add_authority(id);
        let control = AuthorityControl {
            core: self.core.clone(),
            id,
        };
        (Authority(Kind::Fake(id)), control)
    }

    /// The payer must have been declared first (`ambient_payer`): an undeclared one is
    /// `Stopped::Misuse(UnknownPayer)` on its first call, as on the real ledger.
    pub fn ambient(&self, p: AmbientPayer, c: CancelCheck) -> Spend {
        Spend::new(
            self.scripted.clone(),
            Route::Ambient(p),
            c,
            self.hub.clone(),
            Vec::new(),
            Admit::Plain,
        )
    }

    /// BY VALUE: ambient on the default payer, `CancelCheck::never()`.
    pub fn paying(&self) -> Spend {
        self.ambient(self.payer, CancelCheck::never())
    }

    /// BY VALUE: a capped Spend on THIS fake: a fresh capped payer (Unmetered day), one allowance
    /// of `cap` and one attempt under a fresh `WorkKey`, never sealed. `charge_of` and
    /// `reservations` read its rows.
    pub fn cap(&self, cap: Usd) -> Spend {
        let (_, meter) = self.fresh_cap(cap);
        self.cap_spend(meter)
    }

    /// A capped payer, an allowance of `cap` and a root cap under it, all fresh.
    fn fresh_cap(&self, cap: Usd) -> (AllowanceId, MeterId) {
        let payer = test_payer();
        let key = test_allowance_key();
        let work = WorkKey::from(Uuid::new_v4());
        let mut st = lock(&self.core.state);
        st.declare_payer(AnyPayer::Capped(payer), DayCap::Unmetered);
        let allowance = match st.open_allowance(payer, &key, cap) {
            Ok(a) => a,
            Err(e) => panic!("a fresh allowance cannot be refused: {e}"),
        };
        let meter = match st.open_cap(allowance, &work) {
            Ok(m) => m,
            Err(e) => panic!("a fresh work key cannot be refused: {e}"),
        };
        (allowance, meter)
    }

    fn cap_spend(&self, meter: MeterId) -> Spend {
        Spend::new(
            self.scripted.clone(),
            Route::Cap(meter),
            CancelCheck::never(),
            self.hub.clone(),
            vec![Arc::new(CapCount::for_meter(meter))],
            Admit::Plain,
        )
    }

    /// A fault, scripted. SYNC; refusals use `refusing`; `seed` and `charge_of` are the async ones.
    pub fn script(&self, s: Script) {
        self.script_state().push(s);
    }

    /// Releases every call held by `Script::StallBefore(op)`.
    pub fn release(&self, op: Op) {
        self.script_state().release(op);
    }

    fn script_state(&self) -> &Arc<ScriptState> {
        &self.scripted.st
    }

    fn st(&self) -> &ScriptState {
        &self.scripted.st
    }

    /// Simulates process death: every open hold is closed Unknown at its hold, as the app's sweep
    /// would. No counter moves (Rule U); every cap stays open.
    pub fn crash(&self) {
        let now = self.core.now();
        let mut st = lock(&self.core.state);
        for id in st.open_hold_ids() {
            let t = Ticket {
                paid_ref: PaidRef::new(id),
            };
            match st.settle(&t, Actual::Unknown { ended: Ended::Lost }, now) {
                Ok(_) | Err(_) => {}
            }
        }
    }

    pub fn calls(&self) -> Vec<Call> {
        self.st().calls()
    }

    pub fn reservations(&self) -> Vec<ReservationRow> {
        lock(&self.core.state).rows_vec()
    }

    pub fn open_holds(&self) -> Vec<ReservationId> {
        lock(&self.core.state).open_hold_ids()
    }

    /// L1, L2, L3, unconfirmed, the CHECK shapes (`ended`, `listed`, `attempt` included).
    pub fn assert_consistent(&self) {
        lock(&self.core.state).assert_consistent(self.hub.overshoot());
    }

    /// No deadline: waits for in-flight calls and the outbox.
    pub async fn flush(&self) {
        if let Err(p) = self.hub.flush(Duration::from_secs(20)).await {
            panic!("the fake's outbox did not drain: {p}");
        }
    }

    /// Waits for the settle first; panics on a never-issued id.
    pub async fn charge_of(&self, p: PaidRef) -> Charge {
        self.flush().await;
        let found = lock(&self.core.state).cost_of(&[p.id()]);
        match found.as_deref() {
            Ok([Some(c)]) => *c,
            Ok(_) => panic!("charge_of: {p:?} was never issued"),
            Err(f) => panic!("charge_of: the fake could not read {p:?}: {f}"),
        }
    }

    /// Runs an earlier call to that outcome under `key` on the `paying()` payer through the REAL
    /// engine (reserve, then settle or void); a later `pay_once` under `key` meets exactly that row.
    pub async fn seed(&self, key: ReservationId, s: Seeded) {
        let route = Route::Ambient(self.payer);
        let cost = match s {
            Seeded::OkReceived(c) | Seeded::OkDropped(c) | Seeded::ErrStated(c) => c,
            _ => Usd::ZERO,
        };
        let amount = cost.max(Usd::cents(1));
        let Some(hold) = Hold::from_row(amount, HoldKind::Flat) else {
            unreachable!("a cent is not zero")
        };
        let attempt = Attempt::new();
        let reserved = self
            .core
            .reserve(key, hold, &route, &attempt, Weighed::AtTheLimit, None)
            .await;
        let admitted = match reserved {
            Ok(Reserve::Admitted(a)) => a,
            other => panic!("seed: {key:?} is already used or the payer refuses ({other:?})"),
        };
        let stated = |cost, delivery, returned| Actual::Stated {
            cost,
            listed: false,
            delivery,
            returned,
        };
        let actual = match s {
            Seeded::OkReceived(c) => stated(c, Delivery::Received, Returned::Ok),
            Seeded::OkDropped(c) => stated(c, Delivery::Unreceived, Returned::Ok),
            Seeded::OkUnknown => Actual::Unknown {
                ended: Ended::Returned(Returned::Ok),
            },
            Seeded::ErrFree => stated(Usd::ZERO, Delivery::Received, Returned::Err),
            Seeded::ErrStated(c) => stated(c, Delivery::Received, Returned::Err),
            Seeded::ErrUnknown => Actual::Unknown {
                ended: Ended::Returned(Returned::Err),
            },
            Seeded::Open => return,
            Seeded::Voided => {
                let voided = self
                    .core
                    .void(key, hold, &route, NotSent::by_attempt(&attempt))
                    .await;
                if let Err(f) = voided {
                    panic!("seed void: {f}");
                }
                return;
            }
        };
        if let Err(e) = self.core.settle(&admitted.ticket, actual).await {
            panic!("seed settle: {e:?}");
        }
    }

    /// A `Spend` that gets exactly that refusal, by the REAL mechanism, never a script.
    pub fn refusing(&self, r: Refusal) -> Spend {
        match r {
            Refusal::PayerDay => {
                let p = AmbientPayer::from_test_name(&format!("refuse-day-{}", Uuid::new_v4()));
                lock(&self.core.state)
                    .declare_payer(AnyPayer::Ambient(p), DayCap::Limited(Usd::ZERO));
                self.ambient(p, CancelCheck::never())
            }
            Refusal::Cancelled => self.ambient(self.payer, CancelCheck::from_fn(|| true)),
            Refusal::Allowance => {
                let (_, meter) = self.fresh_cap(Usd::ZERO);
                self.cap_spend(meter)
            }
            Refusal::Meter => {
                let (_, root) = self.fresh_cap(Usd::dollars(1));
                let nested = match lock(&self.core.state).open_nested(root, Usd::ZERO) {
                    Ok(m) => m,
                    Err(e) => panic!("a zero sub-cap under a $1 cap is legal: {e}"),
                };
                self.cap_spend(nested)
            }
            Refusal::Overrun => {
                let (_, meter) = self.fresh_cap(Usd::dollars(10));
                // One real overrunning settle trips the meter.
                let now = self.core.now();
                let mut st = lock(&self.core.state);
                let Some(hold) = Hold::from_row(Usd::cents(1), HoldKind::Flat) else {
                    unreachable!("a cent is not zero")
                };
                let attempt = Attempt::new();
                let id = ReservationId::for_new_row();
                let admitted = match st.reserve(
                    id,
                    hold,
                    &Route::Cap(meter),
                    NotSent::by_attempt(&attempt).attempt(),
                    now,
                    Weighed::AtTheLimit,
                ) {
                    Ok(Reserve::Admitted(a)) => a,
                    other => panic!("a fresh $10 cap admits one cent, got {other:?}"),
                };
                let actual = Actual::Stated {
                    cost: Usd::cents(2),
                    listed: false,
                    delivery: Delivery::Received,
                    returned: Returned::Ok,
                };
                if let Err(e) = st.settle(&admitted.ticket, actual, now) {
                    panic!("overrun settle: {e:?}");
                }
                drop(st);
                self.cap_spend(meter)
            }
            Refusal::Sealed => {
                let (_, meter) = self.fresh_cap(Usd::dollars(10));
                if let Err(f) = lock(&self.core.state).seal(meter) {
                    panic!("sealing a fresh cap: {f}");
                }
                self.cap_spend(meter)
            }
        }
    }

    /// Test hook for the contract suite (C51): the sweep took over every close `flush` reported as
    /// never able to run. Crate-private: no test outside the suite calls it.
    #[cfg(feature = "contract-suite")]
    pub(crate) fn forgive_orphans(&self) {
        self.hub.forgive_orphans();
    }

    /// Test hook for C51: kills the outbox thread.
    pub fn kill_outbox(&self) {
        self.hub.kill_outbox();
    }

    /// What is open now in the outbox and in flight.
    pub fn pending(&self) -> crate::config::Pending {
        self.hub.pending()
    }

    /// `flush` with a deadline, as the app calls it at graceful exit.
    pub async fn flush_within(&self, within: Duration) -> Result<(), crate::config::Pending> {
        self.hub.flush(within).await
    }
}

impl Spend {
    /// ONE line for a consumer's test: an in-memory ledger, a payer, an allowance and one attempt
    /// of `cap`; the real engine and the real refusals. Exists only under feature `fakes`.
    pub fn fake_cap(cap: Usd) -> Spend {
        FakeLedger::open().cap(cap)
    }
}

/// Gate every ledger-level op through the script, then run it.
macro_rules! scripted {
    ($self:ident, $op:expr, $fail:expr, |$st:ident| $body:expr) => {{
        match $self.st().enter($op).await {
            Gate::Run => {
                let $st = &mut *lock(&$self.core.state);
                $body
            }
            Gate::FailBefore(f) => $fail(f),
            Gate::FailAfter(f) => {
                {
                    let $st = &mut *lock(&$self.core.state);
                    crate::util::lose_reply($body);
                }
                $fail(f)
            }
            Gate::DelayAfter(d) => {
                let r = {
                    let $st = &mut *lock(&$self.core.state);
                    $body
                };
                tokio::time::sleep(d).await;
                r
            }
        }
    }};
}

#[async_trait]
impl CapLedger for FakeLedger {
    async fn allowance(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        cap: Usd,
    ) -> Result<Allowance, AllowanceError> {
        // Through the scripted engine, so `Op::OpenAllowance` faults apply.
        let id = self.scripted.open_allowance(payer, key, cap).await?;
        Ok(Allowance::new(self.scripted.clone(), self.hub.clone(), id))
    }

    async fn allocation(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
    ) -> Result<Allowance, AllowanceError> {
        let id = self.scripted.open_allocation(payer, key, amount).await?;
        Ok(Allowance::new(self.scripted.clone(), self.hub.clone(), id))
    }
}

#[async_trait]
impl Admin for FakeLedger {
    async fn create_payer(&self, p: Payer, cap: DayCap) -> Result<Applied, SetupError> {
        scripted!(
            self,
            Op::CreatePayer,
            |f| Err(SetupError::Ledger(f)),
            |st| st.create_payer(p, cap)
        )
    }

    async fn set_day_cap(&self, p: AnyPayer, cap: DayCap) -> Result<(), SetupError> {
        scripted!(self, Op::SetDayCap, |f| Err(SetupError::Ledger(f)), |st| st
            .set_day_cap(p, cap))
    }

    async fn grant(&self, a: &AllowanceKey, add: Cap, key: IdemKey) -> Result<Granted, SetupError> {
        scripted!(self, Op::Grant, |f| Err(SetupError::Ledger(f)), |st| st
            .grant(a, add, key.clone()))
    }
}

#[async_trait]
impl Sweeps for FakeLedger {
    async fn seal_swept(&self, cap: &WorkKey) -> Result<Applied, LifecycleError> {
        scripted!(
            self,
            Op::SealSwept,
            |f| Err(LifecycleError::Ledger(f)),
            |st| st.seal_swept(cap)
        )
    }

    async fn stale_open_meters(
        &self,
        older_than: Duration,
        page: Page,
    ) -> Result<StaleMeters, ReadError> {
        let now = self.core.now();
        scripted!(
            self,
            Op::StaleOpenMeters,
            |f| Err(ReadError::Ledger(f)),
            |st| st.stale_open_meters(older_than, &page, now)
        )
    }

    async fn close_abandoned(
        &self,
        t: Abandon<'_>,
        older_than: Duration,
        limit: NonZeroU32,
    ) -> Result<AbandonedSweep, LedgerFault> {
        let now = self.core.now();
        scripted!(self, Op::CloseAbandoned, Err, |st| st
            .close_abandoned(t, older_than, limit, now))
    }
}

#[async_trait]
impl Reads for FakeLedger {
    async fn work_reservations(&self, root: WorkKey, children: &[WorkKey]) -> Result<Option<Vec<ReservationId>>, LedgerFault> {
        crate::engine::Engine::reservation_ids(&*self.core, MeterId::named_path(root, children)).await
    }

    async fn work_spend(&self, root: WorkKey, children: &[WorkKey]) -> Result<Option<Buckets>, ReadError> {
        let meter = MeterId::named_path(root, children);
        match lock(&self.core.state).spend(crate::reads::Counted::Meter(meter), ReadError::CapNotOpen(root)) {
            Ok(buckets) => Ok(Some(buckets)),
            Err(ReadError::CapNotOpen(_)) => Ok(None),
            Err(other) => Err(other),
        }
    }

    async fn spend(&self, of: Scope) -> Result<Buckets, ReadError> {
        let (of, missing) = of.resolve();
        scripted!(self, Op::Spend, |f| Err(ReadError::Ledger(f)), |st| st
            .spend(of, missing.clone()))
    }

    async fn spend_each(
        &self,
        caps: &[WorkKey],
    ) -> Result<Vec<(WorkKey, Option<Buckets>)>, LedgerFault> {
        scripted!(self, Op::SpendEach, Err, |st| st.spend_each(caps))
    }

    async fn admission(&self, of: Scope) -> Result<Admission, ReadError> {
        let (of, missing) = of.resolve();
        scripted!(self, Op::Admission, |f| Err(ReadError::Ledger(f)), |st| st
            .admission(of, missing.clone()))
    }

    async fn room(&self, of: &AllowanceKey) -> Result<Room, ReadError> {
        scripted!(self, Op::Room, |f| Err(ReadError::Ledger(f)), |st| st.room(*of))
    }

    async fn overrun(&self, cap: &WorkKey) -> Result<Option<OverrunRecord>, ReadError> {
        scripted!(self, Op::Overrun, |f| Err(ReadError::Ledger(f)), |st| st
            .overrun(cap.meter(), ReadError::CapNotOpen(*cap)))
    }

    async fn audit(&self, of: Scope) -> Result<Vec<Drift>, ReadError> {
        let (of, missing) = of.resolve();
        scripted!(self, Op::Audit, |f| Err(ReadError::Ledger(f)), |st| st
            .audit(of, missing.clone()))
    }

    async fn cost_of(&self, ids: &[ReservationId]) -> Result<Vec<Option<Charge>>, LedgerFault> {
        scripted!(self, Op::CostOf, Err, |st| st.cost_of(ids))
    }
}

#[async_trait]
impl DayReads for FakeLedger {
    async fn today(&self, p: AnyPayer) -> Result<Today, ReadError> {
        let now = self.core.now();
        scripted!(self, Op::Today, |f| Err(ReadError::Ledger(f)), |st| st
            .today(p, now))
    }
}

#[async_trait]
impl ReplayLedger for FakeLedger {
    async fn record_replay(
        &self,
        id: ReplayId,
        to: ReplayTo,
        recorded: Usd,
    ) -> Result<PaidRef, ReplayError> {
        let id = id.reservation();
        let now = self.core.now();
        scripted!(
            self,
            Op::RecordReplay,
            |f| Err(ReplayError::Ledger(f)),
            |st| st.record_replay(id, to, recorded, now)
        )
    }
}

#[async_trait]
impl Wallets for FakeLedger {
    async fn open_wallet(&self, p: Payer) -> Result<Applied, WalletError> {
        scripted!(
            self,
            Op::OpenWallet,
            |f| Err(WalletError::Ledger(f)),
            |st| st.open_wallet(p)
        )
    }

    async fn top_up(&self, p: Payer, top_up: TopUp, key: IdemKey) -> Result<ToppedUp, WalletError> {
        let now = self.core.now();
        scripted!(
            self,
            Op::TopUp,
            |f| Err(WalletError::Ledger(f)),
            |st| st.top_up(p, &top_up, &key, now)
        )
    }

    async fn wallet(&self, p: Payer) -> Result<WalletNow, ReadError> {
        scripted!(self, Op::Wallet, |f| Err(ReadError::Ledger(f)), |st| st
            .wallet(p))
    }

    async fn bill(&self, f: BillOptions<'_>) -> Result<Billing, WalletError> {
        let now = self.core.now();
        scripted!(
            self,
            Op::Bill,
            |fault| Err(WalletError::Ledger(fault)),
            |st| st.bill(&f, now)
        )
    }

    async fn activity(&self, p: Payer, options: ActivityOptions) -> Result<ActivityPage, ReadError> {
        scripted!(
            self,
            Op::Activity,
            |f| Err(ReadError::Ledger(f)),
            |st| st.activity(p, &options)
        )
    }

    async fn lines(&self, p: Payer, ids: &[LineId]) -> Result<Vec<(LineId, LineState)>, ReadError> {
        scripted!(
            self,
            Op::Lines,
            |f| Err(ReadError::Ledger(f)),
            |st| st.lines(p, ids)
        )
    }

    async fn daily_totals(
        &self,
        p: Payer,
        last_days: std::num::NonZeroU8,
    ) -> Result<Vec<DailyTotal>, ReadError> {
        let now = self.core.now();
        scripted!(
            self,
            Op::DailyTotals,
            |f| Err(ReadError::Ledger(f)),
            |st| st.daily_totals(p, last_days, now)
        )
    }
}

#[cfg(feature = "contract-suite")]
#[async_trait]
impl crate::wallet::AuditWallet for FakeLedger {
    async fn audit_wallet(&self, p: Payer) -> Result<Vec<WalletDrift>, ReadError> {
        scripted!(
            self,
            Op::AuditWallet,
            |f| Err(ReadError::Ledger(f)),
            |st| st.audit_wallet(p)
        )
    }
}
