//! Attacker C: lifecycle, sweeps, reads and setup of the budget organ. Every scenario is generic
//! over the ledger so `break_lifecycle_pg.rs` runs the SAME bodies against Postgres.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::disallowed_methods,
    clippy::cast_possible_truncation,
    clippy::let_underscore_must_use,
    clippy::map_err_ignore,
    clippy::fn_params_excessive_bools,
    dead_code,
    unused_imports,
    reason = "tests, examples and experiments assert and time by panicking and by the wall clock; they are not product code"
)]

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use budget::fakes::{test_allowance_key, test_idem_key, test_payer, FakeClock, FakeLedger};
use budget::ledger::*;
use budget::{
    BadValue, Billed, CallCost, Capped, Ceiling, Effect, FailCost, Floor, Hold, Limit, LedgerFault, Metered,
    MeteredErr, Misuse, NestError, NotActedOn, Once, PayError, Price, Prior, Repeatable, ReservationId, SealReason,
    Spend, Spent, Stopped, Sum, Undecided, Usd, UsdError,
};
use chrono::{DateTime, TimeZone, Utc};
use tokio::sync::{oneshot, Semaphore};
use tokio::task::JoinHandle;
use uuid::Uuid;

pub(crate) const SEAL_WAIT_MS: u32 = 40;

// ---------------------------------------------------------------------------------------------
// vocabulary
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
pub(crate) enum RC {
    Stated(Usd),
    Listed(Price),
    Free,
    Unknown,
}
fn call_cost(c: RC) -> CallCost {
    match c {
        RC::Stated(u) => CallCost::stated(u),
        RC::Listed(p) => CallCost::at_price(p),
        RC::Free => CallCost::free(),
        RC::Unknown => CallCost::unknown(),
    }
}
#[derive(Debug)]
pub(crate) struct Rep(pub(crate) RC);
impl Metered for Rep {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        call_cost(self.0)
    }
}
#[derive(Debug)]
pub(crate) struct Eff(pub(crate) RC);
impl Metered for Eff {
    type Kind = Effect;
    fn cost(&self) -> CallCost {
        call_cost(self.0)
    }
}
#[derive(Debug)]
pub(crate) enum Boom {
    Unknown,
    /// The vendor's documented refusal: nothing was done, nothing was charged.
    Refused,
}
impl MeteredErr for Boom {
    fn cost(&self) -> FailCost {
        match self {
            Boom::Unknown => FailCost::unknown(),
            Boom::Refused => FailCost::not_acted_on(NotActedOn::documented(
                "test vendor",
                "break_lifecycle: a refusal that did nothing",
            )),
        }
    }
}
struct N(Uuid);
impl Noun for N {
    fn noun_id(&self) -> Uuid {
        self.0
    }
}

pub(crate) fn nz(n: u32) -> std::num::NonZeroU32 {
    std::num::NonZeroU32::new(n).unwrap()
}
pub(crate) fn dl(n: u32) -> Usd {
    Usd::dollars(n)
}
/// The hold a `D1`-priced call is admitted under, which an Unknown call reads back as its bound.
fn d1_hold() -> Hold {
    Hold::from(D1)
}
pub(crate) fn c(n: u32) -> Usd {
    Usd::cents(n)
}
pub(crate) fn pr(u: Usd) -> Price {
    Price::new(u).unwrap()
}
pub(crate) const D1: Price = Price::lit("1");
pub(crate) fn t0() -> DateTime<Utc> {
    Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap()
}

pub(crate) type PayRes = Result<Billed<Rep>, PayError<Boom>>;

pub(crate) async fn pay_now(s: &Spend, hold: Price, cost: RC) -> PayRes {
    s.pay(hold, move || async move { Ok(Rep(cost)) }).await
}
pub(crate) fn gated(s: &Spend, hold: Price, gate: &Arc<Semaphore>, cost: RC) -> JoinHandle<PayRes> {
    let (s, g) = (s.clone(), gate.clone());
    tokio::spawn(async move {
        s.pay(hold, move || async move {
            g.acquire().await.unwrap().forget();
            Ok(Rep(cost))
        })
        .await
    })
}
pub(crate) fn limit_of<T, E>(r: &Result<T, PayError<E>>) -> Option<Limit> {
    match r {
        Err(PayError::OutOfMoney(x)) => Some(x.limit),
        _ => None,
    }
}
pub(crate) fn stop_of<T, E>(r: &Result<T, PayError<E>>) -> Option<Stopped> {
    match r {
        Err(PayError::Stopped(s)) => Some(s.clone()),
        _ => None,
    }
}
pub(crate) async fn eventually<F, Fut>(what: &str, mut f: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    for _ in 0..8000 {
        if f().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("timed out waiting for: {what}");
}

/// A Sum must say what it knows and no more.
pub(crate) fn honest(s: Sum) {
    let (f, ce) = s.bounds();
    assert!(f.at_least() <= ce.at_most(), "floor above ceiling: {s:?}");
    match s {
        Sum::Final { total, listed } => {
            assert!(listed <= total, "{s:?}");
            assert_eq!(f.at_least(), total);
            assert_eq!(ce.at_most(), total);
            assert_eq!(s.exact(), Some(total));
            assert_eq!(s.is_confirmed(), listed == Usd::ZERO);
        }
        Sum::Open { floor, listed, open_calls, unknown_calls, .. } => {
            assert!(open_calls + unknown_calls > 0, "Open with nothing open or unknown: {s:?}");
            assert!(listed <= floor.at_least(), "{s:?}");
            assert_eq!(s.exact(), None);
            assert!(!s.is_confirmed());
        }
    }
    assert_eq!(s.listed(), match s { Sum::Final { listed, .. } | Sum::Open { listed, .. } => listed });
}
/// What a Sum should say. Floor and Ceiling cannot be built by hand, so the expectation is plain Usd.
#[derive(Debug, Clone, Copy)]
pub(crate) enum X {
    Final(Usd, Usd),
    Open { floor: Usd, ceiling: Usd, listed: Usd, open: u64, unknown: u64 },
}
pub(crate) fn fin(total: Usd, listed: Usd) -> X {
    X::Final(total, listed)
}
pub(crate) fn is(s: Sum, x: X) -> bool {
    match (s, x) {
        (Sum::Final { total, listed }, X::Final(t, l)) => (total, listed) == (t, l),
        (Sum::Open { floor, ceiling, listed, open_calls, unknown_calls }, X::Open { floor: f, ceiling: ce, listed: l, open, unknown }) => {
            (floor.at_least(), ceiling.at_most(), listed, open_calls, unknown_calls) == (f, ce, l, open, unknown)
        }
        _ => false,
    }
}
/// pay returns when the call is done; the SETTLE lands a moment later by design (outbox), so a read that
/// follows a pay waits for the figure it expects.
pub(crate) async fn sum_becomes<F, Fut>(what: &str, mut read: F, want: X)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Buckets>,
{
    let mut last = None;
    for _ in 0..8000 {
        let b = read().await;
        honest(b.sum());
        if is(b.sum(), want) {
            return;
        }
        last = Some(b.sum());
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("{what}: sum never became {want:?}; last {last:?}");
}
pub(crate) fn exact_of(b: Buckets) -> Usd {
    honest(b.sum());
    b.sum().exact().unwrap_or_else(|| panic!("not final: {:?}", b.sum()))
}
pub(crate) fn sealed_sum(s: Spent) -> Sum {
    match s {
        Spent::Sealed(x) => {
            honest(x);
            x
        }
        other => panic!("seal unread: {other:?}"),
    }
}

// ---------------------------------------------------------------------------------------------
// the environment: one ledger, one controllable clock, one declared ambient payer
// ---------------------------------------------------------------------------------------------

pub(crate) trait Full: Admin + Sweeps + Reads + DayReads + ReplayLedger + CapLedger + Send + Sync + 'static {}
impl<T: Admin + Sweeps + Reads + DayReads + ReplayLedger + CapLedger + Send + Sync + 'static> Full for T {}

pub(crate) struct Env<L: Full> {
    pub(crate) l: Arc<L>,
    pub(crate) clock: FakeClock,
    pub(crate) amb: AmbientPayer,
    pub(crate) ambient: Box<dyn Fn(CancelCheck) -> Spend + Send + Sync>,
}

impl<L: Full> Env<L> {
    pub(crate) async fn payer(&self, cap: DayCap) -> Payer {
        let p = test_payer();
        self.l.create_payer(p, cap).await.unwrap();
        p
    }
    pub(crate) async fn allow(&self, p: Payer, cap: Usd) -> (AllowanceKey, Allowance) {
        let k = test_allowance_key();
        let a = self.l.allowance(p, &k, cap).await.unwrap();
        (k, a)
    }
    pub(crate) async fn fresh(&self, day: DayCap, cap: Usd) -> (Payer, AllowanceKey, Allowance) {
        let p = self.payer(day).await;
        let (k, a) = self.allow(p, cap).await;
        (p, k, a)
    }
    pub(crate) fn advance(&self, d: Duration) {
        self.clock.advance(d);
    }
    pub(crate) async fn in_flight(&self, m: WorkKey, amount: Usd) {
        eventually("holds in flight", || async move {
            self.l.admission(Scope::Cap(m)).await.unwrap().unconfirmed == amount
        })
        .await;
    }
    /// Waits until none of the payer's calls is still open (their settles have landed).
    pub(crate) async fn idle(&self, p: impl Into<AnyPayer> + Copy) {
        eventually("payer idle", || async move {
            self.l.today(p.into()).await.unwrap().buckets.parts().held_calls == 0
        })
        .await;
    }
    pub(crate) async fn today_day(&self, p: impl Into<AnyPayer>) -> Day {
        self.l.today(p.into()).await.unwrap().day
    }
    /// L1-L3 in black-box form: every counter the ledger keeps equals what its rows say.
    pub(crate) async fn clean(&self, p: impl Into<AnyPayer> + Copy, aid: AllowanceKey, caps: &[WorkKey]) {
        let day = self.today_day(p).await;
        let mut ofs = vec![Scope::Allowance(aid), Scope::PayerDay { payer: p.into(), day }];
        ofs.extend(caps.iter().map(|m| Scope::Cap(*m)));
        for of in ofs {
            let drifts = self.l.audit(of).await.unwrap();
            assert!(drifts.is_empty(), "counter drift on {of:?}: {drifts:?}");
        }
    }
}

pub(crate) const SEAL_WAIT: std::num::NonZeroU32 = std::num::NonZeroU32::new(SEAL_WAIT_MS).unwrap();

pub(crate) fn fake_env() -> Env<FakeLedger> {
    let clock = FakeClock::at(t0());
    let amb = AmbientPayer::named("brk-lifecycle");
    let l = Arc::new(
        FakeLedger::new(clock.clone()).seal_wait(SEAL_WAIT).ambient_payer(amb, DayCap::Unmetered),
    );
    let f = l.clone();
    Env { l, clock, amb, ambient: Box::new(move |cc| f.ambient(amb, cc)) }
}

// ---------------------------------------------------------------------------------------------
// a live attempt the test can steer from outside
// ---------------------------------------------------------------------------------------------

pub(crate) struct Live {
    pub(crate) spend: Spend,
    pub(crate) sub: Option<Spend>,
    pub(crate) key: WorkKey,
    fin: Option<oneshot::Sender<()>>,
    join: JoinHandle<Result<Capped<()>, CapError>>,
}
impl Live {
    /// The cap this attempt opened, named by its key.
    pub(crate) fn meter(&self) -> WorkKey {
        self.key
    }
    pub(crate) fn release(&mut self) {
        if let Some(f) = self.fin.take() {
            let _ = f.send(());
        }
    }
    pub(crate) async fn end(mut self) -> Capped<()> {
        self.release();
        self.join.await.unwrap().unwrap()
    }
}
pub(crate) async fn begin(a: &Allowance) -> Live {
    begin_key(a, WorkKey::from(Uuid::new_v4())).await
}
pub(crate) async fn begin_key(a: &Allowance, key: WorkKey) -> Live {
    let (tx_s, rx_s) = oneshot::channel();
    let (tx_f, rx_f) = oneshot::channel::<()>();
    let a = a.clone();
    let join = tokio::spawn(async move {
        a.with_work(&key, move |spend| async move {
            let _ = tx_s.send(spend);
            let _ = rx_f.await;
        })
        .await
    });
    let spend = rx_s.await.expect("with_work refused to open");
    Live { spend, sub: None, key, fin: Some(tx_f), join }
}
pub(crate) async fn begin_nested(a: &Allowance, cap: Usd) -> Live {
    let key = WorkKey::from(Uuid::new_v4());
    let (tx_s, rx_s) = oneshot::channel();
    let (tx_f, rx_f) = oneshot::channel::<()>();
    let a = a.clone();
    let join = tokio::spawn(async move {
        a.with_work(&key, move |spend| async move {
            let root = spend.clone();
            spend
                .with_cap(cap, move |sub| async move {
                    let _ = tx_s.send((root, sub));
                    let _ = rx_f.await;
                })
                .await
                .map(|_| ())
                .unwrap();
        })
        .await
    });
    let (spend, sub) = rx_s.await.expect("nested with_cap refused to open");
    Live { spend, sub: Some(sub), key, fin: Some(tx_f), join }
}

// ---------------------------------------------------------------------------------------------
// SWEEPS
// ---------------------------------------------------------------------------------------------

pub(crate) async fn sweep_seal_vs_owner<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(10)).await;
    let live = begin(&a).await;
    let (m, key) = (live.meter(), live.key);
    assert_eq!(e.l.seal_swept(&m).await.unwrap(), Applied::Now);
    assert_eq!(e.l.seal_swept(&m).await.unwrap(), Applied::Already);
    let r = pay_now(&live.spend, D1, RC::Stated(c(10))).await;
    assert_eq!(stop_of(&r), Some(Stopped::Sealed { reason: SealReason::Swept }));
    let capped = live.end().await;
    assert_eq!(sealed_sum(capped.cap_spent).exact(), Some(Usd::ZERO));
    let again = a.with_work(&key, |_s| async { 0u8 }).await;
    assert!(matches!(again, Err(CapError::Sealed { reason: SealReason::Swept })), "{again:?}");
    let adm = e.l.admission(Scope::Cap(m)).await.unwrap();
    assert_eq!((adm.counted.at_most(), adm.unconfirmed), (Usd::ZERO, Usd::ZERO));
    e.clean(p, k, &[m]).await;
}

pub(crate) async fn sweep_keeps_first_reason<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(10)).await;
    let key = WorkKey::from(Uuid::new_v4());
    let done = a.with_work(&key, |s| async move { pay_now(&s, D1, RC::Stated(c(25))).await.is_ok() }).await.unwrap();
    assert!(done.value);
    assert_eq!(sealed_sum(done.cap_spent).exact(), Some(c(25)));
    assert_eq!(e.l.seal_swept(&key).await.unwrap(), Applied::Already);
    let again = a.with_work(&key, |_s| async { 0u8 }).await;
    assert!(matches!(again, Err(CapError::Sealed { reason: SealReason::Finished })), "{again:?}");
    // a meter nobody opened is a typed error, not a silent seal
    let ghost = WorkKey::from(Uuid::new_v4());
    match e.l.seal_swept(&ghost).await {
        Err(LifecycleError::CapNotOpen(x)) => assert_eq!(x, ghost),
        other => panic!("{other:?}"),
    }
    // and sweeping it did not create it
    assert!(matches!(e.l.spend(Scope::Cap(ghost)).await, Err(ReadError::CapNotOpen(_))));
    e.clean(p, k, &[key]).await;
}

/// The owner's seal and the sweep's seal race: exactly one reason wins, `with_work` never errors and the
/// key's reason afterwards is the winner's.
pub(crate) async fn sweep_race_owner_seal<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(1000)).await;
    let (mut swept, mut finished) = (0, 0);
    for _ in 0..40 {
        let live = begin(&a).await;
        let (key, m) = (live.key, live.meter());
        pay_now(&live.spend, D1, RC::Stated(c(10))).await.unwrap();
        let l2 = e.l.clone();
        let sw = tokio::spawn(async move { l2.seal_swept(&m).await });
        let en = tokio::spawn(live.end());
        let won = sw.await.unwrap().unwrap();
        let capped = en.await.unwrap();
        assert_eq!(sealed_sum(capped.cap_spent).exact(), Some(c(10)));
        let want = match won {
            Applied::Now => {
                swept += 1;
                SealReason::Swept
            }
            Applied::Already => {
                finished += 1;
                SealReason::Finished
            }
        };
        let again = a.with_work(&key, |_s| async { 0u8 }).await;
        assert!(matches!(&again, Err(CapError::Sealed { reason }) if *reason == want), "{again:?} want {want:?}");
        assert_eq!(exact_of(e.l.spend(Scope::Cap(key)).await.unwrap()), c(10));
    }
    eprintln!("sweep_race_owner_seal: swept {swept} finished {finished}");
    e.clean(p, k, &[]).await;
}

/// A sweep never moves a counter and never loses an in-flight call's settle.
pub(crate) async fn sweep_vs_inflight<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(100)).await;
    let live = begin(&a).await;
    let m = live.meter();
    let gate = Arc::new(Semaphore::new(0));
    let hs: Vec<_> = (0..8).map(|_| gated(&live.spend, D1, &gate, RC::Stated(c(50)))).collect();
    e.in_flight(m, dl(8)).await;
    assert_eq!(e.l.seal_swept(&m).await.unwrap(), Applied::Now);
    let adm = e.l.admission(Scope::Cap(m)).await.unwrap();
    assert_eq!((adm.counted.at_most(), adm.unconfirmed), (dl(8), dl(8)), "a sweep moved a counter");
    let r = pay_now(&live.spend, D1, RC::Stated(c(1))).await;
    assert_eq!(stop_of(&r), Some(Stopped::Sealed { reason: SealReason::Swept }));
    // the refused call left no hold behind
    let adm = e.l.admission(Scope::Cap(m)).await.unwrap();
    assert_eq!(adm.counted.at_most(), dl(8));
    gate.add_permits(8);
    for h in hs {
        let r = h.await.unwrap();
        assert!(r.is_ok(), "an in-flight call lost its result to the sweep: {:?}", stop_of(&r));
    }
    eventually("settles land", || async move {
        let a = e.l.admission(Scope::Cap(m)).await.unwrap();
        a.unconfirmed == Usd::ZERO && a.counted.at_most() == dl(4)
    })
    .await;
    assert_eq!(exact_of(e.l.spend(Scope::Cap(live.key)).await.unwrap()), dl(4));
    let capped = live.end().await;
    let (f, ce) = sealed_sum(capped.cap_spent).bounds();
    assert!(f.at_least() <= dl(4) && dl(4) <= ce.at_most(), "seal sum does not contain the truth");
    e.clean(p, k, &[m]).await;
}

/// close_abandoned closes only holds older than the floor, never moves a counter, and a late settle of the
/// original call corrects the row.
pub(crate) async fn abandoned_floor_and_late_settle<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(100)).await;
    let live = begin(&a).await;
    let m = live.meter();
    let gate = Arc::new(Semaphore::new(0));
    let h = gated(&live.spend, D1, &gate, RC::Stated(c(30)));
    e.in_flight(m, dl(1)).await;
    let floor = Duration::from_secs(60);
    let lim = nz(10);
    e.advance(Duration::from_secs(30));
    let s = e.l.close_abandoned(Abandon::Caps(&[m]), floor, lim).await.unwrap();
    assert_eq!((s.closed, s.held, s.more), (0, Usd::ZERO, false), "closed a hold younger than the floor");
    e.advance(Duration::from_secs(31));
    let s = e.l.close_abandoned(Abandon::Caps(&[m]), floor, lim).await.unwrap();
    assert_eq!((s.closed, s.held, s.more), (1, dl(1), false));
    let adm = e.l.admission(Scope::Cap(m)).await.unwrap();
    assert_eq!((adm.counted.at_most(), adm.unconfirmed), (dl(1), dl(1)), "sweep moved a counter (Rule U)");
    // unknown is never zero
    let sum = e.l.spend(Scope::Cap(live.key)).await.unwrap().sum();
    honest(sum);
    match sum {
        Sum::Open { floor, ceiling, unknown_calls, open_calls, .. } => {
            assert_eq!((floor.at_least(), ceiling.at_most(), unknown_calls, open_calls), (Usd::ZERO, dl(1), 1, 0));
        }
        other => panic!("{other:?}"),
    }
    e.clean(p, k, &[m]).await;
    // the original call finally returns and its settle corrects the swept row
    gate.add_permits(1);
    let b = h.await.unwrap().unwrap();
    let id = b.paid_ref.id();
    eventually("late settle corrects", || async move {
        matches!(
            e.l.cost_of(&[id]).await.unwrap()[0],
            Some(Charge::Stated(x)) if x == c(30)
        )
    })
    .await;
    let adm = e.l.admission(Scope::Cap(m)).await.unwrap();
    assert_eq!((adm.counted.at_most(), adm.unconfirmed), (c(30), Usd::ZERO));
    assert_eq!(exact_of(e.l.spend(Scope::Cap(live.key)).await.unwrap()), c(30));
    let _ = live.end().await;
    e.clean(p, k, &[m]).await;
}

pub(crate) async fn abandoned_limit_and_more<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(100)).await;
    let live = begin(&a).await;
    let m = live.meter();
    let gate = Arc::new(Semaphore::new(0));
    let mut hs = vec![];
    for i in 1..=3u32 {
        hs.push(gated(&live.spend, D1, &gate, RC::Stated(c(10))));
        e.in_flight(m, dl(i)).await;
    }
    e.advance(Duration::from_secs(100));
    for i in 4..=5u32 {
        hs.push(gated(&live.spend, D1, &gate, RC::Stated(c(10))));
        e.in_flight(m, dl(i)).await;
    }
    e.advance(Duration::from_secs(10));
    let floor = Duration::from_secs(60);
    let two = nz(2);
    let s = e.l.close_abandoned(Abandon::Caps(&[m]), floor, two).await.unwrap();
    assert_eq!((s.closed, s.held, s.more), (2, dl(2), true));
    let s = e.l.close_abandoned(Abandon::Caps(&[m]), floor, two).await.unwrap();
    assert_eq!((s.closed, s.held, s.more), (1, dl(1), false));
    let s = e.l.close_abandoned(Abandon::Caps(&[m]), floor, two).await.unwrap();
    assert_eq!((s.closed, s.held, s.more), (0, Usd::ZERO, false));
    let parts = e.l.spend(Scope::Cap(live.key)).await.unwrap().parts();
    assert_eq!((parts.unknown_calls, parts.held_calls), (3, 2), "young holds were closed or old ones were not");
    gate.add_permits(5);
    for h in hs {
        assert!(h.await.unwrap().is_ok());
    }
    eventually("all settled", || async move {
        e.l.admission(Scope::Cap(m)).await.unwrap().unconfirmed == Usd::ZERO
    })
    .await;
    assert_eq!(exact_of(e.l.spend(Scope::Cap(live.key)).await.unwrap()), c(50));
    let _ = live.end().await;
    e.clean(p, k, &[m]).await;
}

pub(crate) async fn abandoned_scope<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(100)).await;
    let live = begin(&a).await;
    let m = live.meter();
    let gate = Arc::new(Semaphore::new(0));
    let amb = (e.ambient)(CancelCheck::never());
    let h_amb = gated(&amb, D1, &gate, RC::Stated(c(10)));
    let h_cap = gated(&live.spend, D1, &gate, RC::Stated(c(10)));
    e.in_flight(m, dl(1)).await;
    eventually("ambient hold", || async move {
        e.l.today(e.amb.into()).await.unwrap().buckets.parts().held_calls == 1
    })
    .await;
    e.advance(Duration::from_secs(100));
    let floor = Duration::from_secs(60);
    let lim = nz(10);
    let s = e.l.close_abandoned(Abandon::Ambient, floor, lim).await.unwrap();
    assert_eq!((s.closed, s.held), (1, dl(1)));
    let cap_parts = e.l.spend(Scope::Cap(live.key)).await.unwrap().parts();
    assert_eq!((cap_parts.held_calls, cap_parts.unknown_calls), (1, 0), "Ambient sweep touched a capped meter");
    let amb_parts = e.l.today(e.amb.into()).await.unwrap().buckets.parts();
    assert_eq!((amb_parts.held_calls, amb_parts.unknown_calls), (0, 1));
    let s = e.l.close_abandoned(Abandon::Caps(&[m]), floor, lim).await.unwrap();
    assert_eq!((s.closed, s.held), (1, dl(1)));
    gate.add_permits(2);
    assert!(h_amb.await.unwrap().is_ok());
    assert!(h_cap.await.unwrap().is_ok());
    let _ = live.end().await;
    e.clean(p, k, &[m]).await;
    e.clean(e.amb, k, &[]).await;
}

/// A keyed retry reads InFlight until the sweep, Unknown after, and Billed once the original caller's
/// settle lands: never Voided, never a second dispatch.
pub(crate) async fn keyed_retry_across_sweep<L: Full>(e: &Env<L>) {
    let (_p, _k, a) = e.fresh(DayCap::Unmetered, dl(100)).await;
    let live = begin(&a).await;
    let m = live.meter();
    let key = ReservationId::for_new_row();
    let gate = Arc::new(Semaphore::new(0));
    let (s, g) = (live.spend.clone(), gate.clone());
    let first = tokio::spawn(async move {
        s.pay_once(key, D1, move || async move {
            g.acquire().await.unwrap().forget();
            Ok::<_, Boom>(Eff(RC::Stated(c(30))))
        })
        .await
    });
    e.in_flight(m, dl(1)).await;
    let called = Arc::new(AtomicBool::new(false));
    let replay = |called: Arc<AtomicBool>| {
        let s = live.spend.clone();
        async move {
            s.pay_once(key, D1, move || async move {
                called.store(true, Ordering::SeqCst);
                Ok::<_, Boom>(Eff(RC::Stated(c(30))))
            })
            .await
        }
    };
    match replay(called.clone()).await {
        Ok(Once::Skipped(sk)) => assert_eq!(sk.prior, Prior::Undecided(Undecided::InFlight)),
        other => panic!("{:?}", other.map(|_| ())),
    }
    e.advance(Duration::from_secs(100));
    let floor = Duration::from_secs(60);
    let swept = e.l.close_abandoned(Abandon::Caps(&[m]), floor, nz(5)).await.unwrap();
    assert_eq!(swept.closed, 1);
    match replay(called.clone()).await {
        Ok(Once::Skipped(sk)) => assert_eq!(sk.prior, Prior::Undecided(Undecided::Unknown { bound: d1_hold() })),
        other => panic!("{:?}", other.map(|_| ())),
    }
    gate.add_permits(1);
    let sent = first.await.unwrap().unwrap();
    assert!(matches!(sent, Once::Sent(_)));
    let mut last = None;
    for _ in 0..300 {
        match replay(called.clone()).await {
            Ok(Once::Skipped(sk)) => {
                last = Some(sk.prior);
                if sk.prior == Prior::Billed(c(30)) {
                    break;
                }
                assert!(
                    matches!(sk.prior, Prior::Undecided(Undecided::Unknown { .. } | Undecided::Unclaimed(_))),
                    "retry read {:?}",
                    sk.prior
                );
            }
            other => panic!("{:?}", other.map(|_| ())),
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    assert_eq!(last, Some(Prior::Billed(c(30))), "late settle never corrected the key");
    assert!(!called.load(Ordering::SeqCst), "a keyed retry dispatched the call again");
    let _ = live.end().await;
}

async fn all_stale<L: Full>(e: &Env<L>, floor: Duration, limit: std::num::NonZeroU32) -> Vec<Stale> {
    let mut out = vec![];
    let mut page = Page { limit, after: None };
    for _ in 0..200 {
        let r = e.l.stale_open_meters(floor, page.clone()).await.unwrap();
        assert!(r.meters.len() as u32 <= limit.get(), "page over its limit");
        out.extend(r.meters);
        match r.next {
            None => return out,
            Some(cur) => page = Page { limit, after: Some(cur) },
        }
    }
    panic!("stale_open_meters never ended");
}

pub(crate) async fn stale_paging_complete<L: Full>(e: &Env<L>) {
    let p = e.payer(DayCap::Unmetered).await;
    let gate = Arc::new(Semaphore::new(0));
    let mut lives = vec![];
    let mut hs = vec![];
    let mut want: HashSet<WorkKey> = HashSet::new();
    for _ in 0..13 {
        let (_k, a) = e.allow(p, dl(5)).await;
        let live = begin(&a).await;
        hs.push(gated(&live.spend, D1, &gate, RC::Stated(c(10))));
        e.in_flight(live.meter(), dl(1)).await;
        want.insert(live.key);
        lives.push(live);
    }
    e.advance(Duration::from_secs(120));
    let floor = Duration::from_secs(60);
    for size in [1u32, 4, 7, 13, 14, 100] {
        let got = all_stale(e, floor, nz(size)).await;
        let mut seen = HashSet::new();
        for s in &got {
            assert!(seen.insert(s.key), "cap listed twice at page size {size}");
            assert!(want.contains(&s.key), "listed a cap that is not ours");
            assert_eq!(s.state, MeterState::Open);
        }
        assert_eq!(seen.len(), want.len(), "meters skipped at page size {size}");
    }
    // nothing is older than a day
    let none = all_stale(e, Duration::from_secs(86_400), nz(5)).await;
    assert!(none.is_empty());
    // sealing some mid-walk neither hides nor duplicates the rest
    let lim = nz(4);
    let first = e.l.stale_open_meters(floor, Page { limit: lim, after: None }).await.unwrap();
    let mut seen: HashSet<WorkKey> = first.meters.iter().map(|s| s.key).collect();
    assert_eq!(seen.len(), first.meters.len());
    for l in lives.iter().take(6) {
        e.l.seal_swept(&l.key).await.unwrap();
    }
    let mut next = first.next;
    for _ in 0..50 {
        match next {
            None => break,
            Some(cur) => {
                let r = e.l.stale_open_meters(floor, Page { limit: lim, after: Some(cur) }).await.unwrap();
                for s in r.meters {
                    assert!(seen.insert(s.key), "duplicate across a mid-walk seal");
                }
                next = r.next;
            }
        }
    }
    assert_eq!(seen.len(), want.len(), "a mid-walk seal hid a meter");
    // a cursor belongs to its query: another floor is another query
    let cur = e
        .l
        .stale_open_meters(floor, Page { limit: nz(1), after: None })
        .await
        .unwrap()
        .next
        .expect("13 caps at page size 1 must have a next page");
    let r = e.l.stale_open_meters(Duration::from_secs(61), Page { limit: nz(1), after: Some(cur) }).await;
    assert!(matches!(r, Err(ReadError::CursorMismatch)), "{:?}", r.map(|_| ()));
    gate.add_permits(23);
    for h in hs {
        let _ = h.await.unwrap();
    }
    for l in lives {
        let _ = l.end().await;
    }
}

// `intervals_paging` was removed with `Reads::intervals` (weight audit rev 21: no caller names it).

/// A meter is listed by an AGED OPEN HOLD and nothing else: no call, a settled call and a young hold are not stale.
pub(crate) async fn stale_only_via_aged_open_hold<L: Full>(e: &Env<L>) {
    let p = e.payer(DayCap::Unmetered).await;
    let gate = Arc::new(Semaphore::new(0));
    let (_k1, a1) = e.allow(p, dl(5)).await;
    let (_k2, a2) = e.allow(p, dl(5)).await;
    let (_k3, a3) = e.allow(p, dl(5)).await;
    let (_k4, a4) = e.allow(p, dl(5)).await;
    let none = begin(&a1).await;
    let settled = begin(&a2).await;
    pay_now(&settled.spend, D1, RC::Stated(c(5))).await.unwrap();
    e.idle(p).await;
    let old = begin(&a3).await;
    let h_old = gated(&old.spend, D1, &gate, RC::Stated(c(5)));
    e.in_flight(old.meter(), dl(1)).await;
    e.advance(Duration::from_secs(300));
    let young = begin(&a4).await;
    let h_young = gated(&young.spend, D1, &gate, RC::Stated(c(5)));
    e.in_flight(young.meter(), dl(1)).await;
    e.advance(Duration::from_secs(5));
    let floor = Duration::from_secs(60);
    let got = all_stale(e, floor, nz(2)).await;
    let ids: Vec<_> = got.iter().map(|s| s.key).collect();
    assert_eq!(ids, vec![old.meter()], "stale list: {ids:?}; none {:?} settled {:?} young {:?}", none.meter(), settled.meter(), young.meter());
    gate.add_permits(2);
    let _ = h_old.await;
    let _ = h_young.await;
    for l in [none, settled, old, young] {
        let _ = l.end().await;
    }
}

/// A sweep after midnight must not drag yesterday's hold into today's counter, and the late settle still
/// lands on the day of the reserve.
pub(crate) async fn sweep_after_midnight_keeps_reserve_day<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Limited(dl(5)), dl(100)).await;
    let live = begin(&a).await;
    let m = live.meter();
    let jan1 = Day::from_ymd(2026, 1, 1).unwrap();
    let jan2 = Day::from_ymd(2026, 1, 2).unwrap();
    let gate = Arc::new(Semaphore::new(0));
    let h = gated(&live.spend, pr(dl(2)), &gate, RC::Stated(dl(1)));
    e.in_flight(m, dl(2)).await;
    e.advance(Duration::from_secs(13 * 3600));
    let jan1_counted = || async { e.l.admission(Scope::PayerDay { payer: p.into(), day: jan1 }).await.unwrap() };
    let jan2_counted = || async { e.l.admission(Scope::PayerDay { payer: p.into(), day: jan2 }).await.unwrap() };
    assert_eq!(jan1_counted().await.counted.at_most(), dl(2));
    // seal-then-sweep: close_abandoned works on a SEALED meter's open holds too
    assert_eq!(e.l.seal_swept(&m).await.unwrap(), Applied::Now);
    let floor = Duration::from_secs(3600);
    let s = e.l.close_abandoned(Abandon::Caps(&[m]), floor, nz(5)).await.unwrap();
    assert_eq!((s.closed, s.held), (1, dl(2)), "a sealed meter's aged hold was not closed");
    let (c1, c2) = (jan1_counted().await, jan2_counted().await);
    assert_eq!((c1.counted.at_most(), c1.unconfirmed), (dl(2), dl(2)), "sweep moved yesterday's counter");
    assert_eq!((c2.counted.at_most(), c2.unconfirmed), (Usd::ZERO, Usd::ZERO), "sweep leaked into today's counter");
    let t = e.l.today(p.into()).await.unwrap();
    assert_eq!(t.remaining(), Remaining::Left(dl(5)));
    // empty and absent meter lists close nothing
    let s = e.l.close_abandoned(Abandon::Caps(&[]), floor, nz(5)).await.unwrap();
    assert_eq!(s.closed, 0);
    gate.add_permits(1);
    assert!(h.await.unwrap().is_ok());
    eventually("late settle on the reserve day", || async {
        let c1 = jan1_counted().await;
        c1.counted.at_most() == dl(1) && c1.unconfirmed == Usd::ZERO
    })
    .await;
    assert_eq!(jan2_counted().await.counted.at_most(), Usd::ZERO);
    let _ = live.end().await;
    let a1 = e.l.audit(Scope::PayerDay { payer: p.into(), day: jan1 }).await.unwrap();
    assert!(a1.is_empty(), "{a1:?}");
    e.clean(p, k, &[m]).await;
}

// ---------------------------------------------------------------------------------------------
// SEAL vs IN-FLIGHT, DROP, PANIC
// ---------------------------------------------------------------------------------------------

/// `with_work` ends while a call is still in flight and nobody releases it inside seal_wait: Open, never Final.
pub(crate) async fn seal_with_call_in_flight<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(100)).await;
    let key = WorkKey::from(Uuid::new_v4());
    let gate = Arc::new(Semaphore::new(0));
    let m = key;
    let started = Instant::now();
    let g2 = gate.clone();
    let capped = a
        .with_work(&key, |s| async move {
            let h = gated(&s, D1, &g2, RC::Stated(c(30)));
            e.in_flight(m, dl(1)).await;
            (s, h)
        })
        .await
        .unwrap();
    assert!(started.elapsed() < Duration::from_secs(30));
    let (leaked, h) = capped.value;
    match sealed_sum(capped.cap_spent) {
        Sum::Open { floor, ceiling, open_calls, .. } => {
            assert_eq!((floor.at_least(), ceiling.at_most(), open_calls), (Usd::ZERO, dl(1), 1));
        }
        other => panic!("sealed with a call in flight yet reads {other:?}"),
    }
    // a kept Spend after the seal is Sealed, for pay and for nesting
    let r = pay_now(&leaked, D1, RC::Stated(c(1))).await;
    assert_eq!(stop_of(&r), Some(Stopped::Sealed { reason: SealReason::Finished }));
    let n = leaked.with_cap(dl(1), |_s| async { 1u8 }).await;
    assert!(matches!(n, Err(NestError::Sealed { reason: SealReason::Finished })), "{:?}", n.map(|c| c.value));
    // the in-flight call still settles, and the figure becomes exact
    gate.add_permits(1);
    assert!(h.await.unwrap().is_ok());
    eventually("figure turns exact", || async {
        e.l.spend(Scope::Cap(key)).await.unwrap().sum().exact() == Some(c(30))
    })
    .await;
    let adm = e.l.admission(Scope::Cap(m)).await.unwrap();
    assert_eq!((adm.counted.at_most(), adm.unconfirmed), (c(30), Usd::ZERO));
    e.clean(p, k, &[m]).await;
}

/// The call lands inside seal_wait: the seal waits for it and the Sum is Final.
pub(crate) async fn seal_waits_for_own_calls<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(100)).await;
    let key = WorkKey::from(Uuid::new_v4());
    let gate = Arc::new(Semaphore::new(0));
    let m = key;
    let g2 = gate.clone();
    let capped = a
        .with_work(&key, |s| async move {
            let h = gated(&s, D1, &g2, RC::Stated(c(30)));
            e.in_flight(m, dl(1)).await;
            let g3 = g2.clone();
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(1)).await;
                g3.add_permits(1);
            });
            Some(h)
        })
        .await
        .unwrap();
    assert_eq!(sealed_sum(capped.cap_spent).exact(), Some(c(30)), "seal did not wait for its own in-flight call");
    assert!(capped.value.unwrap().await.unwrap().is_ok());
    e.clean(p, k, &[m]).await;
}

/// Dropping the with_work future, and a panic in f, do NOT seal: key stays open, holds stay counted, the
/// Spend is cancelled, and the sweep seals it Swept.
pub(crate) async fn drop_and_panic_leave_key_open<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(100)).await;
    let gate = Arc::new(Semaphore::new(0));
    // dropped
    let key = WorkKey::from(Uuid::new_v4());
    let m = key;
    let (tx, rx) = oneshot::channel();
    let g2 = gate.clone();
    let fut = a.with_work(&key, move |s| async move {
        let h = gated(&s, D1, &g2, RC::Stated(c(40)));
        let _ = tx.send((s, h));
        std::future::pending::<()>().await;
    });
    // Dropped once the gated call's hold is on the ledger, not after a fixed wait: dropping the attempt
    // cancels its Spends, and a call whose reserve had not yet been admitted by then is voided, so a
    // timer that is shorter than a reserve (Postgres under load) left no hold to observe.
    let mut fut = Box::pin(fut);
    let (leaked, h) = tokio::select! {
        _ = &mut fut => panic!("the pending closure returned"),
        got = rx => got.unwrap(),
    };
    e.in_flight(m, dl(1)).await;
    drop(fut);
    let r = pay_now(&leaked, D1, RC::Stated(c(1))).await;
    assert_eq!(stop_of(&r), Some(Stopped::Cancelled), "a Spend of a dropped attempt must be Cancelled");
    let again = a.with_work(&key, |_s| async { 0u8 }).await;
    assert!(matches!(again, Err(CapError::KeyInUse)), "{again:?}");
    // the hold stays counted at its bound
    let adm = e.l.admission(Scope::Cap(m)).await.unwrap();
    assert_eq!((adm.counted.at_most(), adm.unconfirmed), (dl(1), dl(1)));
    assert_eq!(e.l.seal_swept(&m).await.unwrap(), Applied::Now);
    let again = a.with_work(&key, |_s| async { 0u8 }).await;
    assert!(matches!(again, Err(CapError::Sealed { reason: SealReason::Swept })), "{again:?}");
    gate.add_permits(1);
    assert!(h.await.unwrap().is_ok());
    eventually("settled after sweep", || async {
        e.l.spend(Scope::Cap(key)).await.unwrap().sum().exact() == Some(c(40))
    })
    .await;
    // panicked
    let key2 = WorkKey::from(Uuid::new_v4());
    let (a2, k2) = (a.clone(), key2);
    let j = tokio::spawn(async move {
        a2.with_work(&k2, |_s| async {
            if true {
                panic!("boom");
            }
        })
        .await
    });
    assert!(j.await.unwrap_err().is_panic());
    let again = a.with_work(&key2, |_s| async { 0u8 }).await;
    assert!(matches!(again, Err(CapError::KeyInUse)), "{again:?}");
    assert_eq!(e.l.seal_swept(&key2).await.unwrap(), Applied::Now);
    // the next attempt is a NEW key on the same allowance and works
    let ok = a.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move { pay_now(&s, D1, RC::Stated(c(5))).await.is_ok() }).await.unwrap();
    assert!(ok.value);
    e.clean(p, k, &[m, key2]).await;
}

/// Many tasks open the same key: exactly one runs f.
pub(crate) async fn same_key_opened_concurrently<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(100)).await;
    let key = WorkKey::from(Uuid::new_v4());
    let ran = Arc::new(AtomicU32::new(0));
    let mut js = vec![];
    for _ in 0..16 {
        let (a, ran) = (a.clone(), ran.clone());
        js.push(tokio::spawn(async move {
            a.with_work(&key, move |s| async move {
                ran.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(5)).await;
                pay_now(&s, D1, RC::Stated(c(10))).await.is_ok()
            })
            .await
        }));
    }
    let (mut ok, mut in_use, mut sealed) = (0, 0, 0);
    for j in js {
        match j.await.unwrap() {
            Ok(_) => ok += 1,
            Err(CapError::KeyInUse) => in_use += 1,
            Err(CapError::Sealed { reason: SealReason::Finished }) => sealed += 1,
            Err(other) => panic!("{other:?}"),
        }
    }
    assert_eq!((ok, ran.load(Ordering::SeqCst)), (1, 1), "in_use {in_use} sealed {sealed}");
    assert_eq!(exact_of(e.l.spend(Scope::Cap(key)).await.unwrap()), c(10));
    e.clean(p, k, &[key]).await;
}

/// Pays racing the sweep: each is Ok or Sealed(Swept), and no refused call leaves a ghost hold.
pub(crate) async fn sweep_races_pays<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(10_000)).await;
    for _ in 0..8 {
        let live = begin(&a).await;
        let m = live.meter();
        let mut hs = vec![];
        for i in 0..20 {
            let s = live.spend.clone();
            hs.push(tokio::spawn(async move { pay_now(&s, D1, RC::Stated(c(50))).await }));
            if i == 7 {
                tokio::task::yield_now().await;
            }
        }
        let l2 = e.l.clone();
        let sw = tokio::spawn(async move { l2.seal_swept(&m).await });
        let mut ok = 0u32;
        for h in hs {
            let r = h.await.unwrap();
            match &r {
                Ok(_) => ok += 1,
                Err(PayError::Stopped(Stopped::Sealed { reason: SealReason::Swept })) => {}
                Err(PayError::Stopped(Stopped::Sealed { reason: SealReason::Finished })) => {
                    panic!("sealed Finished while only the sweep sealed")
                }
                Err(_) => panic!("unexpected refusal {:?}", stop_of(&r)),
            }
        }
        sw.await.unwrap().unwrap();
        eventually("no hold left open", || async move {
            let a = e.l.admission(Scope::Cap(m)).await.unwrap();
            a.unconfirmed == Usd::ZERO
        })
        .await;
        let adm = e.l.admission(Scope::Cap(m)).await.unwrap();
        assert_eq!(adm.counted.at_most(), c(50 * ok), "ghost hold: counted differs from {ok} settled calls");
        assert_eq!(exact_of(e.l.spend(Scope::Cap(live.key)).await.unwrap()), c(50 * ok));
        let _ = live.end().await;
        e.clean(p, k, &[m]).await;
    }
}

// ---------------------------------------------------------------------------------------------
// SETUP
// ---------------------------------------------------------------------------------------------

pub(crate) async fn setup_allowance_idempotency<L: Full>(e: &Env<L>) {
    let p = e.payer(DayCap::Unmetered).await;
    let q = e.payer(DayCap::Unmetered).await;
    let k = test_allowance_key();
    e.l.allowance(p, &k, dl(5)).await.unwrap();
    e.l.allowance(p, &k, dl(5)).await.unwrap();
    match e.l.allowance(p, &k, dl(6)).await {
        Err(AllowanceError::NumbersChanged { existing, asked }) => {
            assert_eq!((existing, asked), (dl(5), dl(6)));
        }
        other => panic!("{other:?}"),
    }
    match e.l.allowance(q, &k, dl(5)).await {
        Err(AllowanceError::OwnerMismatch { existing }) => assert_eq!(existing, p),
        other => panic!("{other:?}"),
    }
    let ghost = test_payer();
    match e.l.allowance(ghost, &test_allowance_key(), dl(5)).await {
        Err(AllowanceError::UnknownPayer(x)) => assert_eq!(x, ghost),
        other => panic!("{other:?}"),
    }
    // the rejected calls changed nothing: the FIRST cap stands, still owned by p
    let a = e.l.allowance(p, &k, dl(5)).await.unwrap();
    let live = begin(&a).await;
    let r = pay_now(&live.spend, pr(dl(6)), RC::Stated(c(1))).await;
    assert_eq!(limit_of(&r), Some(Limit::Allowance));
    pay_now(&live.spend, pr(dl(5)), RC::Stated(dl(5))).await.unwrap();
    let _ = live.end().await;
    // a grant never changes what a repeat call must pass, a repeat call never undoes a grant
    let g = e.l.grant(&k, Cap::new(dl(3)).unwrap(), IdemKey::of(&N(Uuid::new_v4()))).await.unwrap();
    assert_eq!(g.cap_now, dl(8));
    let a = e.l.allowance(p, &k, dl(5)).await.unwrap();
    let r = e.l.allowance(p, &k, dl(8)).await;
    assert!(matches!(r, Err(AllowanceError::NumbersChanged { .. })), "{r:?}");
    let live = begin(&a).await;
    pay_now(&live.spend, pr(dl(3)), RC::Stated(dl(3))).await.unwrap();
    let r = pay_now(&live.spend, pr(c(1)), RC::Stated(c(1))).await;
    assert_eq!(limit_of(&r), Some(Limit::Allowance), "cap is 8 after the grant, a repeat call reset it?");
    let _ = live.end().await;
    // cap 0 is legal and refuses everything
    let (k0, a0) = e.allow(p, Usd::ZERO).await;
    let live = begin(&a0).await;
    let r = pay_now(&live.spend, D1, RC::Stated(c(1))).await;
    match r {
        Err(PayError::OutOfMoney(x)) => {
            assert_eq!(x.limit, Limit::Allowance);
            assert_eq!((x.cap, x.asked), (Usd::ZERO, dl(1)));
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
    let _ = live.end().await;
    // nothing is set aside from the day cap: two allowances of 100 under a day cap of 5
    let p5 = e.payer(DayCap::Limited(dl(5))).await;
    e.allow(p5, dl(100)).await;
    e.allow(p5, dl(100)).await;
    let _ = k0;
}

pub(crate) async fn setup_allowance_concurrent<L: Full>(e: &Env<L>) {
    // 32 first calls, same everything
    let p = e.payer(DayCap::Unmetered).await;
    let k = test_allowance_key();
    let mut js = vec![];
    for _ in 0..32 {
        let (l, ) = (e.l.clone(),);
        js.push(tokio::spawn(async move { l.allowance(p, &k, dl(5)).await.map(|_| ()) }));
    }
    for j in js {
        j.await.unwrap().unwrap();
    }
    // two payers race for one key: one wins all, the other gets OwnerMismatch{winner}
    let (pa, pb) = (e.payer(DayCap::Unmetered).await, e.payer(DayCap::Unmetered).await);
    let k2 = test_allowance_key();
    let mut js = vec![];
    for i in 0..32 {
        let l = e.l.clone();
        let who = if i % 2 == 0 { pa } else { pb };
        js.push((who, tokio::spawn(async move { l.allowance(who, &k2, dl(5)).await.map(|_| ()) })));
    }
    let mut winner = None;
    let mut oks: HashMap<Payer, u32> = HashMap::new();
    let mut losers = vec![];
    for (who, j) in js {
        match j.await.unwrap() {
            Ok(()) => *oks.entry(who).or_default() += 1,
            Err(AllowanceError::OwnerMismatch { existing }) => {
                winner = Some(existing);
                losers.push((who, existing));
            }
            Err(other) => panic!("{other:?}"),
        }
    }
    assert_eq!(oks.len(), 1, "both payers own one allowance: {oks:?}");
    let won = *oks.keys().next().unwrap();
    assert_eq!(oks[&won], 16);
    assert_eq!(losers.len(), 16);
    assert!(losers.iter().all(|(who, ex)| *ex == won && *who != won));
    let _ = winner;
    // two caps race: the first stands for everybody
    let p3 = e.payer(DayCap::Unmetered).await;
    let k3 = test_allowance_key();
    let mut js = vec![];
    for i in 0..32u32 {
        let l = e.l.clone();
        let cap = if i % 2 == 0 { dl(5) } else { dl(7) };
        js.push((cap, tokio::spawn(async move { l.allowance(p3, &k3, cap).await.map(|_| ()) })));
    }
    let mut ok_caps = HashSet::new();
    let mut existing_seen = HashSet::new();
    for (cap, j) in js {
        match j.await.unwrap() {
            Ok(()) => {
                ok_caps.insert(cap);
            }
            Err(AllowanceError::NumbersChanged { existing, asked }) => {
                assert_eq!(asked, cap);
                existing_seen.insert(existing);
            }
            Err(other) => panic!("{other:?}"),
        }
    }
    assert_eq!(ok_caps.len(), 1, "two different opening caps both succeeded: {ok_caps:?}");
    assert_eq!(existing_seen, ok_caps, "losers were told a cap other than the winner's");
}

/// N attempts of one allowance, all at once: never more than the allowance.
pub(crate) async fn attempts_share_one_allowance<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(5)).await;
    let mut js = vec![];
    for _ in 0..16 {
        let a = a.clone();
        js.push(tokio::spawn(async move {
            a.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move { pay_now(&s, D1, RC::Stated(dl(1))).await }).await
        }));
    }
    let (mut ok, mut out) = (0, 0);
    for j in js {
        let capped = j.await.unwrap().unwrap();
        match capped.value {
            Ok(_) => ok += 1,
            Err(PayError::OutOfMoney(x)) => {
                assert_eq!(x.limit, Limit::Allowance);
                out += 1;
            }
            Err(other) => panic!("{:?}", stop_of::<(), Boom>(&Err(other))),
        }
    }
    assert_eq!((ok, out), (5, 11));
    assert_eq!(exact_of(e.l.spend(Scope::Allowance(k)).await.unwrap()), dl(5));
    e.clean(p, k, &[]).await;
}

pub(crate) async fn setup_create_payer<L: Full>(e: &Env<L>) {
    let p = test_payer();
    assert_eq!(e.l.create_payer(p, DayCap::Limited(dl(5))).await.unwrap(), Applied::Now);
    assert_eq!(e.l.create_payer(p, DayCap::Limited(dl(5))).await.unwrap(), Applied::Already);
    for asked in [DayCap::Limited(dl(6)), DayCap::Unmetered, DayCap::Limited(Usd::ZERO)] {
        match e.l.create_payer(p, asked).await {
            Err(SetupError::CapConflict(CapConflict { payer, existing, asked: a2 })) => {
                assert_eq!((payer, existing, a2), (AnyPayer::from(p), DayCap::Limited(dl(5)), asked));
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(e.l.today(p.into()).await.unwrap().cap, DayCap::Limited(dl(5)), "a refused create changed the cap");
    // Limited(0) and Unmetered are values, each idempotent
    let z = test_payer();
    assert_eq!(e.l.create_payer(z, DayCap::Limited(Usd::ZERO)).await.unwrap(), Applied::Now);
    assert_eq!(e.l.create_payer(z, DayCap::Limited(Usd::ZERO)).await.unwrap(), Applied::Already);
    let u = test_payer();
    assert_eq!(e.l.create_payer(u, DayCap::Unmetered).await.unwrap(), Applied::Now);
    assert_eq!(e.l.create_payer(u, DayCap::Unmetered).await.unwrap(), Applied::Already);
    // concurrent create, two caps
    let np = test_payer();
    let mut js = vec![];
    for i in 0..32u32 {
        let l = e.l.clone();
        let cap = DayCap::Limited(if i % 2 == 0 { dl(5) } else { dl(6) });
        js.push((cap, tokio::spawn(async move { l.create_payer(np, cap).await })));
    }
    let (mut now, mut already, mut ok_caps) = (0, 0, HashSet::new());
    for (cap, j) in js {
        match j.await.unwrap() {
            Ok(Applied::Now) => {
                now += 1;
                ok_caps.insert(cap);
            }
            Ok(Applied::Already) => {
                already += 1;
                ok_caps.insert(cap);
            }
            Err(SetupError::CapConflict(CapConflict { existing, asked, .. })) => assert_eq!(asked, cap, "{existing:?}"),
            Err(other) => panic!("{other:?}"),
        }
    }
    assert_eq!((now, ok_caps.len(), already), (1, 1, 15));
    assert_eq!(e.l.today(np.into()).await.unwrap().cap, *ok_caps.iter().next().unwrap());
}

pub(crate) async fn grant_semantics<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(5)).await;
    let idem = IdemKey::of(&N(Uuid::new_v4()));
    let add3 = Cap::new(dl(3)).unwrap();
    assert_eq!(e.l.grant(&k, add3, idem.clone()).await.unwrap().cap_now, dl(8));
    assert_eq!(e.l.grant(&k, add3, idem.clone()).await.unwrap().cap_now, dl(8), "a replayed grant added money again");
    match e.l.grant(&k, Cap::new(dl(4)).unwrap(), idem.clone()).await {
        Err(SetupError::KeyConflict { allowance, key, granted, asked }) => {
            assert_eq!((allowance, key, granted, asked), (k, idem.clone(), add3, Cap::new(dl(4)).unwrap()));
        }
        other => panic!("{other:?}"),
    }
    // the refused conflicting grant added nothing; a replay still says 8
    assert_eq!(e.l.grant(&k, add3, idem.clone()).await.unwrap().cap_now, dl(8));
    let g = e.l.grant(&k, Cap::new(c(50)).unwrap(), IdemKey::of(&N(Uuid::new_v4()))).await.unwrap();
    assert_eq!(g.cap_now, c(850));
    // scope is per allowance: the same key on another allowance is independent
    let (k2, _a2) = e.allow(p, dl(1)).await;
    assert_eq!(e.l.grant(&k2, Cap::new(dl(7)).unwrap(), idem.clone()).await.unwrap().cap_now, dl(8));
    // never-opened allowance and a zero grant
    let ghost = test_allowance_key();
    match e.l.grant(&ghost, add3, test_idem_key()).await {
        Err(SetupError::AllowanceNotOpen(id)) => assert_eq!(id, ghost),
        other => panic!("{other:?}"),
    }
    assert_eq!(Cap::new(Usd::ZERO), Err(BadValue::Zero));
    // the money is real: 8.50 can now be spent in one attempt, not a cent more
    let live = begin(&a).await;
    pay_now(&live.spend, pr(c(850)), RC::Stated(c(850))).await.unwrap();
    let r = pay_now(&live.spend, pr(Usd::from_micro_usd(1).unwrap()), RC::Stated(Usd::from_micro_usd(1).unwrap())).await;
    assert_eq!(limit_of(&r), Some(Limit::Allowance));
    let _ = live.end().await;
    // concurrent: same key x16 adds once, distinct keys x16 add 16 times
    let (_p3, k3, _a3) = e.fresh(DayCap::Unmetered, dl(10)).await;
    let same = IdemKey::of(&N(Uuid::new_v4()));
    let mut js = vec![];
    for _ in 0..16 {
        let (l, kk, ik) = (e.l.clone(), k3, same.clone());
        js.push(tokio::spawn(async move { l.grant(&kk, Cap::new(dl(1)).unwrap(), ik).await }));
    }
    for j in js {
        assert_eq!(j.await.unwrap().unwrap().cap_now, dl(11), "same-key concurrent grants added more than once");
    }
    let mut js = vec![];
    for _ in 0..16 {
        let (l, kk) = (e.l.clone(), k3);
        js.push(tokio::spawn(async move { l.grant(&kk, Cap::new(dl(1)).unwrap(), IdemKey::of(&N(Uuid::new_v4()))).await }));
    }
    for j in js {
        j.await.unwrap().unwrap();
    }
    let g = e.l.grant(&k3, Cap::new(c(1)).unwrap(), IdemKey::of(&N(Uuid::new_v4()))).await.unwrap();
    assert_eq!(g.cap_now, c(2701), "lost or duplicated concurrent grants");
}

pub(crate) async fn grant_overflow<L: Full>(e: &Env<L>) {
    let p = e.payer(DayCap::Unmetered).await;
    let max = Usd::from_micro_usd(i64::MAX as u64).unwrap();
    let (k, a) = e.allow(p, max).await;
    let one = Cap::new(Usd::from_micro_usd(1).unwrap()).unwrap();
    let r = e.l.grant(&k, one, IdemKey::of(&N(Uuid::new_v4()))).await;
    assert!(r.is_err(), "grant past i64::MAX micro-dollars succeeded: {r:?}");
    // the allowance is intact and still spends
    let live = begin(&a).await;
    pay_now(&live.spend, pr(dl(1)), RC::Stated(dl(1))).await.unwrap();
    let _ = live.end().await;
    assert_eq!(exact_of(e.l.spend(Scope::Allowance(k)).await.unwrap()), dl(1));
}

pub(crate) async fn day_cap_semantics<L: Full>(e: &Env<L>) {
    let (p, _k, a) = e.fresh(DayCap::Limited(dl(5)), dl(5000)).await;
    let live = begin(&a).await;
    pay_now(&live.spend, pr(dl(3)), RC::Stated(dl(3))).await.unwrap();
    e.idle(p).await;
    e.l.set_day_cap(p.into(), DayCap::Limited(dl(1))).await.unwrap();
    let t = e.l.today(p.into()).await.unwrap();
    assert_eq!(t.cap, DayCap::Limited(dl(1)));
    assert_eq!(t.remaining(), Remaining::Over(dl(2)));
    let r = pay_now(&live.spend, pr(c(10)), RC::Stated(c(10))).await;
    match r {
        Err(PayError::OutOfMoney(x)) => {
            assert_eq!(x.limit, Limit::PayerDay);
            assert_eq!((x.cap, x.settled, x.asked), (dl(1), dl(3), c(10)));
        }
        other => panic!("{:?}", other.map(|_| ())),
    }
    e.l.set_day_cap(p.into(), DayCap::Limited(dl(3))).await.unwrap();
    assert_eq!(e.l.today(p.into()).await.unwrap().remaining(), Remaining::Left(Usd::ZERO));
    let r = pay_now(&live.spend, pr(c(1)), RC::Stated(c(1))).await;
    assert_eq!(limit_of(&r), Some(Limit::PayerDay));
    e.l.set_day_cap(p.into(), DayCap::Limited(dl(4))).await.unwrap();
    pay_now(&live.spend, pr(dl(1)), RC::Stated(dl(1))).await.unwrap();
    let r = pay_now(&live.spend, pr(c(1)), RC::Stated(c(1))).await;
    assert_eq!(limit_of(&r), Some(Limit::PayerDay));
    // paused
    e.l.set_day_cap(p.into(), DayCap::Limited(Usd::ZERO)).await.unwrap();
    let r = pay_now(&live.spend, pr(c(1)), RC::Stated(c(1))).await;
    assert_eq!(limit_of(&r), Some(Limit::PayerDay));
    assert_eq!(e.l.today(p.into()).await.unwrap().remaining(), Remaining::Over(dl(4)));
    // unmetered: no brake, counters still run
    e.l.set_day_cap(p.into(), DayCap::Unmetered).await.unwrap();
    let t = e.l.today(p.into()).await.unwrap();
    assert_eq!((t.cap, t.remaining()), (DayCap::Unmetered, Remaining::Unlimited));
    pay_now(&live.spend, pr(dl(1000)), RC::Stated(dl(1000))).await.unwrap();
    sum_becomes("unmetered day", || async { e.l.today(p.into()).await.unwrap().buckets }, fin(dl(1004), Usd::ZERO)).await;
    let _ = live.end().await;
    // a payer that was never created is never created by set_day_cap
    let ghost = test_payer();
    let r = e.l.set_day_cap(ghost.into(), DayCap::Limited(dl(1))).await;
    assert!(matches!(r, Err(SetupError::UnknownPayer(x)) if x == AnyPayer::from(ghost)), "{r:?}");
    assert!(matches!(e.l.today(ghost.into()).await, Err(ReadError::UnknownPayer(_))));
    // the ambient payer is capped the same way
    e.l.set_day_cap(e.amb.into(), DayCap::Limited(dl(1))).await.unwrap();
    let amb = (e.ambient)(CancelCheck::never());
    let r = amb.pay(pr(dl(2)), || async { Ok::<_, Boom>(Rep(RC::Stated(c(1)))) }).await;
    assert_eq!(limit_of(&r), Some(Limit::PayerDay));
    amb.pay(pr(dl(1)), || async { Ok::<_, Boom>(Rep(RC::Stated(dl(1)))) }).await.unwrap();
    // set_day_cap is not create_payer: an ambient payer nobody declared is unknown too
    let r = e.l.set_day_cap(AmbientPayer::named("brk-never-declared").into(), DayCap::Unmetered).await;
    assert!(matches!(r, Err(SetupError::UnknownPayer(_))), "{r:?}");
}

/// Two allowances of one payer share one day cap.
pub(crate) async fn day_cap_shared_by_allowances<L: Full>(e: &Env<L>) {
    let p = e.payer(DayCap::Limited(dl(6))).await;
    let (_k1, a1) = e.allow(p, dl(100)).await;
    let (_k2, a2) = e.allow(p, dl(100)).await;
    let mut js = vec![];
    for i in 0..20 {
        let a = if i % 2 == 0 { a1.clone() } else { a2.clone() };
        js.push(tokio::spawn(async move {
            a.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move { pay_now(&s, D1, RC::Stated(dl(1))).await }).await
        }));
    }
    let mut ok = 0;
    for j in js {
        match j.await.unwrap().unwrap().value {
            Ok(_) => ok += 1,
            Err(PayError::OutOfMoney(x)) => assert_eq!(x.limit, Limit::PayerDay),
            Err(_) => panic!("unexpected"),
        }
    }
    assert_eq!(ok, 6);
    assert_eq!(exact_of(e.l.today(p.into()).await.unwrap().buckets), dl(6));
}

// ---------------------------------------------------------------------------------------------
// READS
// ---------------------------------------------------------------------------------------------

pub(crate) async fn reads_unopened_vs_zero<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(5)).await;
    let zero = |b: Buckets| {
        assert_eq!(b.sum(), Sum::Final { total: Usd::ZERO, listed: Usd::ZERO });
        assert_eq!((b.parts().reservations, b.parts().free_calls, b.parts().listed_calls), (0, 0, 0));
        assert!(b.sum().is_confirmed());
    };
    zero(e.l.spend(Scope::Allowance(k)).await.unwrap());
    let day = e.today_day(p).await;
    zero(e.l.spend(Scope::PayerDay { payer: p.into(), day }).await.unwrap());
    zero(e.l.spend(Scope::PayerDay { payer: p.into(), day: Day::from_ymd(2000, 1, 1).unwrap() }).await.unwrap());
    zero(e.l.today(p.into()).await.unwrap().buckets);
    // an opened meter with nothing reserved is zero, not an error
    let live = begin(&a).await;
    let m = live.meter();
    zero(e.l.spend(Scope::Cap(live.key)).await.unwrap());
    zero(e.l.spend(Scope::Cap(m)).await.unwrap());
    let adm = e.l.admission(Scope::Cap(m)).await.unwrap();
    assert_eq!((adm.counted.at_most(), adm.unconfirmed), (Usd::ZERO, Usd::ZERO));
    assert!(e.l.overrun(&m).await.unwrap().is_none());
    // a meter with no reservations is Final zero even after its seal
    let m2 = live.meter();
    let done = live.end().await;
    assert_eq!(sealed_sum(done.cap_spent), Sum::Final { total: Usd::ZERO, listed: Usd::ZERO });
    zero(e.l.spend(Scope::Cap(m2)).await.unwrap());
    // everything unopened is a typed error, never a zero
    let ghost = WorkKey::from(Uuid::new_v4());
    let gm = ghost;
    let ga = test_allowance_key();
    let gp = test_payer();
    assert!(matches!(e.l.spend(Scope::Cap(ghost)).await, Err(ReadError::CapNotOpen(x)) if x == gm));
    assert!(matches!(e.l.spend(Scope::Cap(gm)).await, Err(ReadError::CapNotOpen(_))));
    assert!(matches!(e.l.spend(Scope::Allowance(ga)).await, Err(ReadError::AllowanceNotOpen(x)) if x == ga));
    assert!(matches!(e.l.spend(Scope::PayerDay { payer: gp.into(), day }).await, Err(ReadError::UnknownPayer(_))));
    assert!(matches!(e.l.admission(Scope::Cap(gm)).await, Err(ReadError::CapNotOpen(_))));
    assert!(matches!(e.l.admission(Scope::Allowance(ga)).await, Err(ReadError::AllowanceNotOpen(_))));
    assert!(matches!(e.l.admission(Scope::PayerDay { payer: gp.into(), day }).await, Err(ReadError::UnknownPayer(_))));
    assert!(matches!(e.l.overrun(&gm).await, Err(ReadError::CapNotOpen(_))));
    assert!(e.l.audit(Scope::Cap(gm)).await.is_err());
    assert!(e.l.audit(Scope::Allowance(ga)).await.is_err());
    // spend_each tolerates ghosts, in order
    let m3 = begin(&a).await;
    let each = e.l.spend_each(&[m2, gm, m3.meter(), gm]).await.unwrap();
    assert_eq!(each.iter().map(|(m, _)| *m).collect::<Vec<_>>(), vec![m2, gm, m3.meter(), gm]);
    assert!(each[0].1.is_some() && each[1].1.is_none());
    assert!(each[2].1.is_some() && each[3].1.is_none());
    assert!(e.l.spend_each(&[]).await.unwrap().is_empty());
    assert!(e.l.cost_of(&[]).await.unwrap().is_empty());
    let _ = m3.end().await;
}

/// A meter is its whole family; nested spend is counted exactly once at every level.
pub(crate) async fn family_reads_count_once<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(50)).await;
    let live = begin(&a).await;
    let m = live.meter();
    pay_now(&live.spend, D1, RC::Stated(dl(1))).await.unwrap();
    let n1 = live
        .spend
        .with_cap(dl(4), |s1| async move {
            pay_now(&s1, pr(dl(2)), RC::Stated(dl(2))).await.unwrap();
            let n2 = s1
                .with_cap(dl(2), |s2| async move {
                    pay_now(&s2, D1, RC::Stated(c(30))).await.unwrap();
                })
                .await
                .unwrap();
            n2.cap_spent
        })
        .await
        .unwrap();
    assert_eq!(sealed_sum(n1.value).exact(), Some(c(30)), "innermost cap's own family");
    assert_eq!(sealed_sum(n1.cap_spent).exact(), Some(c(230)), "middle cap: itself plus nested, once");
    let total = c(330);
    e.idle(p).await;
    assert_eq!(exact_of(e.l.spend(Scope::Cap(live.key)).await.unwrap()), total);
    assert_eq!(exact_of(e.l.spend(Scope::Cap(m)).await.unwrap()), total, "a root meter read must be its whole family");
    let each = e.l.spend_each(&[m]).await.unwrap();
    match &each[0].1 {
        Some(b) => assert_eq!(exact_of(*b), total, "spend_each must read the family too"),
        None => panic!(),
    }
    assert_eq!(exact_of(e.l.spend(Scope::Allowance(k)).await.unwrap()), total);
    assert_eq!(exact_of(e.l.today(p.into()).await.unwrap().buckets), total);
    let adm = e.l.admission(Scope::Cap(m)).await.unwrap();
    assert_eq!(adm.counted.at_most(), total);
    let adm = e.l.admission(Scope::Allowance(k)).await.unwrap();
    assert_eq!(adm.counted.at_most(), total);
    let b = e.l.spend(Scope::Cap(live.key)).await.unwrap();
    assert_eq!(b.parts().reservations, 3);
    assert_eq!(b.parts().stated, total);
    let done = live.end().await;
    assert_eq!(sealed_sum(done.cap_spent).exact(), Some(total), "root seal must count nested spend once");
    e.clean(p, k, &[m]).await;
}

pub(crate) async fn sums_stay_honest<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(1000)).await;
    let live = begin(&a).await;
    let m = live.meter();
    let read = || async { e.l.spend(Scope::Cap(live.key)).await.unwrap() };
    // stated
    pay_now(&live.spend, D1, RC::Stated(c(20))).await.unwrap();
    sum_becomes("stated", read, fin(c(20), Usd::ZERO)).await;
    assert!(read().await.sum().is_confirmed());
    // listed (at_price): in total, apart in listed, never confirmed
    pay_now(&live.spend, pr(c(50)), RC::Listed(pr(c(50)))).await.unwrap();
    sum_becomes("listed", read, fin(c(70), c(50))).await;
    let b = read().await;
    assert!(!b.sum().is_confirmed());
    assert_eq!(b.parts().listed_calls, 1);
    // free: the only zero, counted
    pay_now(&live.spend, D1, RC::Free).await.unwrap();
    sum_becomes("free", read, fin(c(70), c(50))).await;
    assert_eq!(read().await.parts().free_calls, 1);
    // an Ok with unknown cost stays at its hold, flagged
    pay_now(&live.spend, D1, RC::Unknown).await.unwrap();
    let want = X::Open { floor: c(70), ceiling: c(170), listed: c(50), open: 0, unknown: 1 };
    sum_becomes("unknown", read, want).await;
    // plus an in-flight call
    let gate = Arc::new(Semaphore::new(0));
    let h = gated(&live.spend, pr(dl(2)), &gate, RC::Stated(c(40)));
    e.in_flight(m, dl(3)).await;
    let want = X::Open { floor: c(70), ceiling: c(370), listed: c(50), open: 1, unknown: 1 };
    sum_becomes("unknown plus open", read, want).await;
    gate.add_permits(1);
    h.await.unwrap().unwrap();
    let want = X::Open { floor: c(110), ceiling: c(210), listed: c(50), open: 0, unknown: 1 };
    sum_becomes("settled beside unknown", read, want).await;
    // a refused-before-send error (FailCost::refused) is $0 and in no number
    let r = live.spend.pay(D1, || async { Err::<Rep, _>(Boom::Refused) }).await;
    assert!(matches!(r, Err(PayError::Call { .. })));
    let want = X::Open { floor: c(110), ceiling: c(210), listed: c(50), open: 0, unknown: 1 };
    sum_becomes("refused 4xx adds nothing", read, want).await;
    let done = live.end().await;
    honest(sealed_sum(done.cap_spent));
    e.clean(p, k, &[m]).await;
}

pub(crate) async fn cost_of_order_and_never_issued<L: Full>(e: &Env<L>) {
    let (_p, _k, a) = e.fresh(DayCap::Unmetered, dl(100)).await;
    let live = begin(&a).await;
    let ida = pay_now(&live.spend, D1, RC::Stated(c(10))).await.unwrap().paid_ref.id();
    let idb = pay_now(&live.spend, D1, RC::Unknown).await.unwrap().paid_ref.id();
    let idc = pay_now(&live.spend, D1, RC::Free).await.unwrap().paid_ref.id();
    let never = ReservationId::for_new_row();
    let ids = [idc, never, ida, ida, never, idb];
    eventually("three settles landed", || async {
        let g = e.l.cost_of(&[ida, idb, idc]).await.unwrap();
        g[0] == Some(Charge::Stated(c(10)))
            && g[1] == Some(Charge::Unknown { bound: d1_hold() })
            && g[2] == Some(Charge::Stated(Usd::ZERO))
    })
    .await;
    let got = e.l.cost_of(&ids).await.unwrap();
    assert_eq!(got.len(), ids.len());
    let st = |i: usize| got[i];
    assert_eq!(st(0), Some(Charge::Stated(Usd::ZERO)));
    assert_eq!(st(1), None);
    assert_eq!(st(2), Some(Charge::Stated(c(10))));
    assert_eq!(st(3), st(2));
    assert_eq!(st(4), None);
    assert_eq!(st(5), Some(Charge::Unknown { bound: d1_hold() }));
    // held, voided (cancelled before send), failed-unknown, through keyed calls whose ids we know
    let gate = Arc::new(Semaphore::new(0));
    let k_held = ReservationId::for_new_row();
    let (s, g) = (live.spend.clone(), gate.clone());
    let h = tokio::spawn(async move {
        s.pay_once(k_held, D1, move || async move {
            g.acquire().await.unwrap().forget();
            Ok::<_, Boom>(Eff(RC::Stated(c(7))))
        })
        .await
    });
    e.in_flight(live.meter(), dl(2)).await; // the Unknown row above still counts its dollar
    let r = e.l.cost_of(&[k_held]).await.unwrap();
    assert_eq!(r[0], Some(Charge::Held(dl(1))));
    let flag = Arc::new(AtomicBool::new(true));
    let amb = (e.ambient)(CancelCheck::from_fn(move || flag.load(Ordering::SeqCst)));
    let k_void = ReservationId::for_new_row();
    let r = amb.pay_once(k_void, D1, || async { Ok::<_, Boom>(Eff(RC::Stated(c(7)))) }).await;
    assert!(matches!(r, Err(PayError::Stopped(Stopped::Cancelled))));
    let r = e.l.cost_of(&[k_void]).await.unwrap();
    assert_eq!(r[0], Some(Charge::Voided));
    gate.add_permits(1);
    assert!(matches!(h.await.unwrap().unwrap(), Once::Sent(_)));
    eventually("settled", || async {
        e.l.cost_of(&[k_held]).await.unwrap()[0] == Some(Charge::Stated(c(7)))
    })
    .await;
    let _ = live.end().await;
}

pub(crate) async fn today_rollover_bills_reserve_day<L: Full>(e: &Env<L>) {
    let (p, _k, a) = e.fresh(DayCap::Limited(dl(5)), dl(1000)).await;
    let live = begin(&a).await;
    let m = live.meter();
    let jan1 = Day::from_ymd(2026, 1, 1).unwrap();
    let jan2 = Day::from_ymd(2026, 1, 2).unwrap();
    assert_eq!(jan2.pred(), Some(jan1));
    pay_now(&live.spend, pr(dl(2)), RC::Stated(dl(2))).await.unwrap();
    // one millisecond before midnight
    e.advance(Duration::from_millis(11 * 3_600_000 + 59 * 60_000 + 59_000 + 999));
    let t = e.l.today(p.into()).await.unwrap();
    assert_eq!(t.day, jan1);
    assert_eq!(t.resets_at, Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap());
    let gate = Arc::new(Semaphore::new(0));
    let h = gated(&live.spend, D1, &gate, RC::Stated(c(40)));
    e.in_flight(m, dl(1)).await;
    e.advance(Duration::from_millis(1));
    let t = e.l.today(p.into()).await.unwrap();
    assert_eq!(t.day, jan2, "the day did not roll at exactly midnight");
    assert_eq!(t.resets_at, Utc.with_ymd_and_hms(2026, 1, 3, 0, 0, 0).unwrap());
    assert_eq!(t.buckets.sum(), Sum::Final { total: Usd::ZERO, listed: Usd::ZERO }, "yesterday's hold leaked into today");
    let j1 = e.l.spend(Scope::PayerDay { payer: p.into(), day: jan1 }).await.unwrap();
    honest(j1.sum());
    assert_eq!(j1.sum().bounds().1.at_most(), dl(3));
    gate.add_permits(1);
    h.await.unwrap().unwrap();
    eventually("jan 1 settled", || async {
        e.l.spend(Scope::PayerDay { payer: p.into(), day: jan1 }).await.unwrap().sum().exact() == Some(c(240))
    })
    .await;
    // the settle was booked on the day of its reserve, not today
    let t = e.l.today(p.into()).await.unwrap();
    assert_eq!(t.buckets.sum().bounds().1.at_most(), Usd::ZERO);
    let adm = e.l.admission(Scope::PayerDay { payer: p.into(), day: jan2 }).await.unwrap();
    assert_eq!(adm.counted.at_most(), Usd::ZERO);
    let adm = e.l.admission(Scope::PayerDay { payer: p.into(), day: jan1 }).await.unwrap();
    assert_eq!((adm.counted.at_most(), adm.unconfirmed), (c(240), Usd::ZERO));
    // the day cap is fresh today
    pay_now(&live.spend, pr(dl(5)), RC::Stated(dl(5))).await.unwrap();
    let r = pay_now(&live.spend, pr(c(1)), RC::Stated(c(1))).await;
    assert_eq!(limit_of(&r), Some(Limit::PayerDay));
    assert_eq!(e.l.today(p.into()).await.unwrap().remaining(), Remaining::Left(Usd::ZERO));
    let _ = live.end().await;
    e.clean(p, _k, &[m]).await;
    let a1 = e.l.audit(Scope::PayerDay { payer: p.into(), day: jan1 }).await.unwrap();
    assert!(a1.is_empty(), "{a1:?}");
}

pub(crate) async fn overrun_reads<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(50)).await;
    let live = begin(&a).await;
    let m = live.meter();
    assert!(e.l.overrun(&m).await.unwrap().is_none());
    pay_now(&live.spend, D1, RC::Stated(c(150))).await.unwrap();
    eventually("overrun recorded", || async { e.l.overrun(&m).await.unwrap().is_some() }).await;
    let rec = e.l.overrun(&m).await.unwrap().expect("a stated cost above the hold must record overrun");
    assert_eq!((rec.excess, rec.kind), (c(50), HoldKind::Flat));
    eventually("allowance counter carries the excess", || async {
        e.l.admission(Scope::Allowance(k)).await.unwrap().counted.at_most() == c(150)
    })
    .await;
    let r = pay_now(&live.spend, D1, RC::Stated(c(1))).await;
    assert_eq!(limit_of(&r), Some(Limit::Overrun));
    let t = e.l.today(p.into()).await.unwrap();
    assert_eq!(t.overrun_meters, 1);
    assert_eq!(exact_of(t.buckets), c(150));
    // a Split hold is recorded as Split, and the FIRST overrun's kind stays
    let live2 = begin(&a).await;
    let split = budget::Hold::split(budget::Split { estimated: dl(1), enforced: Usd::ZERO, miss: budget::MissFactor::from_per_mille(0) }).unwrap();
    live2.spend.pay(split, || async { Ok::<_, Boom>(Rep(RC::Stated(dl(2)))) }).await.unwrap();
    eventually("split overrun recorded", || async { e.l.overrun(&live2.meter()).await.unwrap().is_some() }).await;
    let rec2 = e.l.overrun(&live2.meter()).await.unwrap().unwrap();
    assert_eq!((rec2.excess, rec2.kind), (dl(1), HoldKind::Split));
    pay_now(&live2.spend, D1, RC::Stated(c(1))).await.err();
    let rec2b = e.l.overrun(&live2.meter()).await.unwrap().unwrap();
    assert_eq!(rec2b.kind, HoldKind::Split);
    // another attempt of the same allowance is not stopped by this meter's overrun
    let live3 = begin(&a).await;
    pay_now(&live3.spend, D1, RC::Stated(c(1))).await.unwrap();
    // ambient: excess lands in ambient_overrun, the day cap is the brake
    let amb = (e.ambient)(CancelCheck::never());
    amb.pay(D1, || async { Ok::<_, Boom>(Rep(RC::Stated(c(150)))) }).await.unwrap();
    eventually("ambient overrun", || async {
        e.l.today(e.amb.into()).await.unwrap().ambient_overrun == c(50)
    })
    .await;
    amb.pay(D1, || async { Ok::<_, Boom>(Rep(RC::Stated(c(1)))) }).await.unwrap();
    let _ = live.end().await;
    let _ = live2.end().await;
    let _ = live3.end().await;
    e.clean(p, k, &[m]).await;
}

pub(crate) async fn admission_tracks_holds<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(50)).await;
    let live = begin(&a).await;
    let m = live.meter();
    let gate = Arc::new(Semaphore::new(0));
    let h = gated(&live.spend, D1, &gate, RC::Stated(c(40)));
    e.in_flight(m, dl(1)).await;
    let day = e.today_day(p).await;
    for of in [Scope::Cap(m), Scope::Allowance(k), Scope::PayerDay { payer: p.into(), day }] {
        let adm = e.l.admission(of).await.unwrap();
        assert_eq!((adm.counted.at_most(), adm.unconfirmed), (dl(1), dl(1)), "{of:?}");
    }
    gate.add_permits(1);
    h.await.unwrap().unwrap();
    for of in [Scope::Cap(m), Scope::Allowance(k), Scope::PayerDay { payer: p.into(), day }] {
        eventually("settled admission", || {
            async move {
                let a = e.l.admission(of).await.unwrap();
                a.counted.at_most() == c(40) && a.unconfirmed == Usd::ZERO
            }
        })
        .await;
    }
    let _ = live.end().await;
}

// ---------------------------------------------------------------------------------------------
// REPLAY LEDGER
// ---------------------------------------------------------------------------------------------

pub(crate) async fn replay_moves_no_counter<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Limited(dl(5)), dl(5)).await;
    let live = begin(&a).await;
    let m = live.meter();
    let day = e.today_day(p).await;
    let counters = || async {
        let mut v = vec![];
        for of in [Scope::Cap(m), Scope::Allowance(k), Scope::PayerDay { payer: p.into(), day }] {
            let a = e.l.admission(of).await.unwrap();
            v.push((a.counted.at_most(), a.unconfirmed));
        }
        (v, e.l.today(p.into()).await.unwrap().remaining())
    };
    let before = counters().await;
    let rid = ReplayId::from_uuid(Uuid::new_v4()).unwrap();
    let r1 = e.l.record_replay(rid, ReplayTo::Cap(m), c(50)).await.unwrap();
    let r2 = e.l.record_replay(rid, ReplayTo::Cap(m), c(50)).await.unwrap();
    assert_eq!(r1, r2, "same id and amount must return the same PaidRef");
    match e.l.record_replay(rid, ReplayTo::Cap(m), c(60)).await {
        Err(ReplayError::OtherAmount { reservation, recorded, attempted }) => {
            assert_eq!((reservation.uuid(), recorded, attempted), (rid_uuid(r1), c(50), c(60)));
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(counters().await, before, "a replay moved a counter");
    let b = e.l.spend(Scope::Cap(live.key)).await.unwrap();
    assert_eq!(b.sum(), Sum::Final { total: Usd::ZERO, listed: Usd::ZERO }, "a replay is in no number");
    assert_eq!((b.parts().replayed, b.parts().replayed_calls, b.parts().reservations), (c(50), 1, 1));
    assert_eq!(e.l.cost_of(&[r1.id()]).await.unwrap()[0], Some(Charge::Replayed(c(50))));
    // a real reservation is not a replay target
    let real = pay_now(&live.spend, D1, RC::Stated(c(10))).await.unwrap().paid_ref;
    let r = e.l.record_replay(ReplayId::from_uuid(real.uuid()).unwrap(), ReplayTo::Cap(m), c(10)).await;
    assert!(matches!(r, Err(ReplayError::IsRealCall { reservation }) if reservation.uuid() == real.uuid()), "{r:?}");
    // the same replay id and amount from another owner: neither an amount nor a real call
    let (_p2, _k2, a2) = e.fresh(DayCap::Limited(dl(5)), dl(5)).await;
    let live2 = begin(&a2).await;
    let r = e.l.record_replay(rid, ReplayTo::Cap(live2.meter()), c(50)).await;
    assert!(matches!(r, Err(ReplayError::OtherOwner { reservation }) if reservation.uuid() == rid_uuid(r1)), "{r:?}");
    let _ = live2.end().await;
    // a replay does not consume the allowance: all 5 dollars are still spendable minus the real 0.10
    e.idle(p).await;
    pay_now(&live.spend, pr(c(490)), RC::Stated(c(490))).await.unwrap();
    // unknown targets are typed
    let ghost = WorkKey::from(Uuid::new_v4());
    let r = e.l.record_replay(ReplayId::from_uuid(Uuid::new_v4()).unwrap(), ReplayTo::Cap(ghost), c(1)).await;
    assert!(matches!(r, Err(ReplayError::UnknownCap(x)) if x == ghost), "{r:?}");
    let r = e.l.record_replay(ReplayId::from_uuid(Uuid::new_v4()).unwrap(), ReplayTo::Ambient(AmbientPayer::named("brk-never-declared")), c(1)).await;
    assert!(matches!(r, Err(ReplayError::UnknownPayer(_))), "{r:?}");
    assert_eq!(ReplayId::from_uuid(Uuid::nil()), Err(BadValue::Nil));
    // ambient replay moves no day counter
    let adm0 = e.l.admission(Scope::PayerDay { payer: e.amb.into(), day }).await.unwrap().counted.at_most();
    e.l.record_replay(ReplayId::from_uuid(Uuid::new_v4()).unwrap(), ReplayTo::Ambient(e.amb), c(5)).await.unwrap();
    let t = e.l.today(e.amb.into()).await.unwrap();
    assert_eq!(t.buckets.sum(), Sum::Final { total: Usd::ZERO, listed: Usd::ZERO });
    assert_eq!((t.buckets.parts().replayed, t.buckets.parts().replayed_calls), (c(5), 1));
    assert_eq!(e.l.admission(Scope::PayerDay { payer: e.amb.into(), day }).await.unwrap().counted.at_most(), adm0);
    let _ = live.end().await;
    e.clean(p, k, &[m]).await;
    e.clean(e.amb, k, &[]).await;
}
fn rid_uuid(p: budget::PaidRef) -> Uuid {
    p.uuid()
}

// ---------------------------------------------------------------------------------------------
// NESTED CAPS
// ---------------------------------------------------------------------------------------------

pub(crate) async fn nested_limits_and_depth<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(5)).await;
    let live = begin(&a).await;
    let m = live.meter();
    // ExceedsParent, never clamped
    let r = live.spend.with_cap(dl(6), |_s| async { 1u8 }).await;
    assert!(matches!(r, Err(NestError::ExceedsParent { parent, asked }) if (parent, asked) == (dl(5), dl(6))), "{:?}", r.map(|c| c.value));
    // equal to the parent is fine
    assert!(live.spend.with_cap(dl(5), |_s| async { 1u8 }).await.is_ok());
    // 3 levels fine, the 4th is TooDeep; a child above its middle parent is ExceedsParent{parent: middle}
    let out = live
        .spend
        .with_cap(dl(5), |s1| async move {
            s1.with_cap(dl(4), |s2| async move {
                let too_big = s2.with_cap(dl(5), |_s| async { 1u8 }).await.map(|c| c.value);
                let deep = s2
                    .with_cap(dl(3), |s3| async move { s3.with_cap(dl(2), |_s| async { 1u8 }).await.map(|c| c.value) })
                    .await
                    .unwrap()
                    .value;
                (too_big, deep)
            })
            .await
            .unwrap()
            .value
        })
        .await
        .unwrap()
        .value;
    assert_eq!(out.0, Err(NestError::ExceedsParent { parent: dl(4), asked: dl(5) }));
    assert_eq!(out.1, Err(NestError::TooDeep));
    // ambient has nothing to nest under
    let ran = Arc::new(AtomicBool::new(false));
    let r2 = ran.clone();
    let amb = (e.ambient)(CancelCheck::never());
    let r = amb.with_cap(dl(1), move |_s| async move { r2.store(true, Ordering::SeqCst) }).await;
    assert!(matches!(r, Err(NestError::NotUnderCap)), "{:?}", r.map(|_| ()));
    assert!(!ran.load(Ordering::SeqCst), "closure ran under a refused nest");
    // opening a sub-cap sets nothing aside: inside a cap of 5, the outer handle can still spend all of the
    // allowance, and the sub-cap is then refused by the level above it
    let outer = live.spend.clone();
    let out = live
        .spend
        .with_cap(dl(5), |sub| async move {
            pay_now(&outer, pr(dl(4)), RC::Stated(dl(4))).await.unwrap();
            let big = pay_now(&sub, pr(dl(2)), RC::Stated(dl(2))).await;
            let small = pay_now(&sub, D1, RC::Stated(dl(1))).await.is_ok();
            (limit_of(&big), small)
        })
        .await
        .unwrap();
    assert_eq!(out.value, (Some(Limit::Allowance), true));
    // a call bigger than the sub-cap is a Meter refusal, and the refused hold left nothing counted
    let (_p2, k2, a2) = e.fresh(DayCap::Unmetered, dl(50)).await;
    let live2 = begin(&a2).await;
    let before = e.l.admission(Scope::Allowance(k2)).await.unwrap().counted.at_most();
    let out = live2
        .spend
        .with_cap(dl(2), |sub| async move {
            let r = pay_now(&sub, pr(dl(3)), RC::Stated(dl(3))).await;
            match r {
                Err(PayError::OutOfMoney(x)) => Some((x.limit, x.cap, x.asked)),
                _ => None,
            }
        })
        .await
        .unwrap();
    assert_eq!(out.value, Some((Limit::Meter, dl(2), dl(3))));
    assert_eq!(out.cap_spent_sum(), Usd::ZERO);
    let after = e.l.admission(Scope::Allowance(k2)).await.unwrap().counted.at_most();
    assert_eq!(before, after);
    let _ = live.end().await;
    let _ = live2.end().await;
    e.clean(p, k, &[m]).await;
}

trait CappedExt {
    fn cap_spent_sum(&self) -> Usd;
}
impl<R> CappedExt for Capped<R> {
    fn cap_spent_sum(&self) -> Usd {
        sealed_sum(self.cap_spent.clone()).exact().expect("final")
    }
}

pub(crate) async fn nested_sealing<L: Full>(e: &Env<L>) {
    let (p, k, a) = e.fresh(DayCap::Unmetered, dl(50)).await;
    // a nested cap ends with its closure: a kept sub-Spend is Sealed(Finished) while the root lives on
    let live = begin(&a).await;
    let m = live.meter();
    let n = live.spend.with_cap(dl(2), |s| async move { s }).await.unwrap();
    let leaked = n.value;
    let r = pay_now(&leaked, D1, RC::Stated(c(1))).await;
    assert_eq!(stop_of(&r), Some(Stopped::Sealed { reason: SealReason::Finished }));
    let r = leaked.with_cap(dl(1), |_s| async { 1u8 }).await;
    assert!(matches!(r, Err(NestError::Sealed { reason: SealReason::Finished })), "{:?}", r.map(|c| c.value));
    pay_now(&live.spend, D1, RC::Stated(c(1))).await.unwrap();
    let _ = live.end().await;
    // the sweep seals the root: its nested caps die with it
    let live = begin_nested(&a, dl(3)).await;
    let m2 = live.meter();
    let sub = live.sub.clone().unwrap();
    pay_now(&sub, D1, RC::Stated(c(50))).await.unwrap();
    assert_eq!(e.l.seal_swept(&m2).await.unwrap(), Applied::Now);
    let r = pay_now(&sub, D1, RC::Stated(c(1))).await;
    assert_eq!(stop_of(&r), Some(Stopped::Sealed { reason: SealReason::Swept }), "nested cap survived its root's seal");
    let r = pay_now(&live.spend, D1, RC::Stated(c(1))).await;
    assert_eq!(stop_of(&r), Some(Stopped::Sealed { reason: SealReason::Swept }));
    let r = sub.with_cap(dl(1), |_s| async { 1u8 }).await;
    assert!(matches!(r, Err(NestError::Sealed { reason: SealReason::Swept })), "{:?}", r.map(|c| c.value));
    let r = live.spend.with_cap(dl(1), |_s| async { 1u8 }).await;
    assert!(matches!(r, Err(NestError::Sealed { reason: SealReason::Swept })), "{:?}", r.map(|c| c.value));
    let done = live.end().await;
    assert_eq!(sealed_sum(done.cap_spent).exact(), Some(c(50)), "nested spend counted once in the root's seal");
    e.clean(p, k, &[m, m2]).await;
}

// ---------------------------------------------------------------------------------------------
// wrappers: one fake test per scenario here, one ignored Postgres test per scenario in the pg file
// ---------------------------------------------------------------------------------------------

#[macro_export]
macro_rules! all_scenarios {
    ($m:ident) => {
        $m!(sweep_seal_vs_owner);
        $m!(sweep_keeps_first_reason);
        $m!(sweep_race_owner_seal);
        $m!(sweep_vs_inflight);
        $m!(abandoned_floor_and_late_settle);
        $m!(abandoned_limit_and_more);
        $m!(abandoned_scope);
        $m!(keyed_retry_across_sweep);
        $m!(stale_paging_complete);
        $m!(stale_only_via_aged_open_hold);
        $m!(sweep_after_midnight_keeps_reserve_day);
        $m!(seal_with_call_in_flight);
        $m!(seal_waits_for_own_calls);
        $m!(drop_and_panic_leave_key_open);
        $m!(same_key_opened_concurrently);
        $m!(sweep_races_pays);
        $m!(setup_allowance_idempotency);
        $m!(setup_allowance_concurrent);
        $m!(attempts_share_one_allowance);
        $m!(setup_create_payer);
        $m!(grant_semantics);
        $m!(grant_overflow);
        $m!(day_cap_semantics);
        $m!(day_cap_shared_by_allowances);
        $m!(reads_unopened_vs_zero);
        $m!(family_reads_count_once);
        $m!(sums_stay_honest);
        $m!(cost_of_order_and_never_issued);
        $m!(today_rollover_bills_reserve_day);
        $m!(overrun_reads);
        $m!(admission_tracks_holds);
        $m!(replay_moves_no_counter);
        $m!(nested_limits_and_depth);
        $m!(nested_sealing);
    };
}

macro_rules! fake_test {
    ($name:ident) => {
        #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
        async fn $name() {
            let e = fake_env();
            tokio::time::timeout(Duration::from_secs(50), super::$name(&e)).await.expect("scenario exceeded 50s");
        }
    };
}
mod fake_wrappers {
    use super::*;
    all_scenarios!(fake_test);
}

// ---------------------------------------------------------------------------------------------
// fake-only: scripted faults, crash, and the pure value types
// ---------------------------------------------------------------------------------------------

mod fake_only {
    use super::*;
    use budget::fakes::{Op, Script};

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn crash_moves_no_counter() {
        let e = fake_env();
        let (p, k, a) = e.fresh(DayCap::Unmetered, dl(10)).await;
        let live = begin(&a).await;
        let m = live.meter();
        let gate = Arc::new(Semaphore::new(0));
        let h = gated(&live.spend, D1, &gate, RC::Stated(c(10)));
        e.in_flight(m, dl(1)).await;
        e.l.crash();
        let adm = e.l.admission(Scope::Cap(m)).await.unwrap();
        assert_eq!((adm.counted.at_most(), adm.unconfirmed), (dl(1), dl(1)));
        honest(e.l.spend(Scope::Cap(live.key)).await.unwrap().sum());
        e.clean(p, k, &[m]).await;
        gate.add_permits(1);
        let _ = h.await;
        let _ = live.end().await;
    }

    /// A lost ack on grant must not add money twice when the app retries the same grant.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn grant_lost_ack_then_retry_adds_once() {
        let e = fake_env();
        let (_p, k, _a) = e.fresh(DayCap::Unmetered, dl(5)).await;
        let idem = IdemKey::of(&N(Uuid::new_v4()));
        e.l.script(Script::FailAfterCommit { op: Op::Grant, fault: LedgerFault::Unavailable });
        let r = e.l.grant(&k, Cap::new(dl(3)).unwrap(), idem.clone()).await;
        assert!(matches!(r, Err(SetupError::Ledger(_))), "{r:?}");
        let g = e.l.grant(&k, Cap::new(dl(3)).unwrap(), idem.clone()).await.unwrap();
        assert_eq!(g.cap_now, dl(8), "retry of a grant whose ack was lost added the money again (or lost it)");
        e.l.script(Script::FailNext { op: Op::Grant, fault: LedgerFault::Unavailable });
        let idem2 = IdemKey::of(&N(Uuid::new_v4()));
        assert!(e.l.grant(&k, Cap::new(dl(1)).unwrap(), idem2.clone()).await.is_err());
        assert_eq!(e.l.grant(&k, Cap::new(dl(1)).unwrap(), idem2).await.unwrap().cap_now, dl(9));
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn setup_lost_acks_are_idempotent() {
        let e = fake_env();
        let p = test_payer();
        e.l.script(Script::FailAfterCommit { op: Op::CreatePayer, fault: LedgerFault::Unavailable });
        assert!(e.l.create_payer(p, DayCap::Limited(dl(5))).await.is_err());
        assert_eq!(e.l.create_payer(p, DayCap::Limited(dl(5))).await.unwrap(), Applied::Already);
        let k = test_allowance_key();
        e.l.script(Script::FailAfterCommit { op: Op::OpenAllowance, fault: LedgerFault::Unavailable });
        assert!(matches!(e.l.allowance(p, &k, dl(5)).await, Err(AllowanceError::Ledger(_))));
        e.l.allowance(p, &k, dl(5)).await.unwrap();
        e.l.script(Script::FailAfterCommit { op: Op::SetDayCap, fault: LedgerFault::Unavailable });
        assert!(e.l.set_day_cap(p.into(), DayCap::Limited(dl(7))).await.is_err());
        e.l.set_day_cap(p.into(), DayCap::Limited(dl(7))).await.unwrap();
        assert_eq!(e.l.today(p.into()).await.unwrap().cap, DayCap::Limited(dl(7)));
    }

    /// A fault on the seal is handed to the outbox: the attempt reports Unread, then the key IS sealed
    /// Finished and the figure is readable.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn seal_fault_goes_to_outbox() {
        let e = fake_env();
        let (p, k, a) = e.fresh(DayCap::Unmetered, dl(10)).await;
        let key = WorkKey::from(Uuid::new_v4());
        e.l.script(Script::FailNext { op: Op::Seal, fault: LedgerFault::Unavailable });
        let capped = a.with_work(&key, |s| async move { pay_now(&s, D1, RC::Stated(c(25))).await.is_ok() }).await.unwrap();
        assert!(capped.value);
        assert!(matches!(capped.cap_spent, Spent::Unread { .. }), "{:?}", capped.cap_spent);
        e.l.flush().await;
        let again = a.with_work(&key, |_s| async { 0u8 }).await;
        assert!(matches!(again, Err(CapError::Sealed { reason: SealReason::Finished })), "{again:?}");
        assert_eq!(exact_of(e.l.spend(Scope::Cap(key)).await.unwrap()), c(25));
        e.clean(p, k, &[key]).await;
    }

    /// Contract: CapError::Ledger means "before f ran: nothing written" and f is not run.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn open_cap_fault_writes_nothing() {
        let e = fake_env();
        let (_p, _k, a) = e.fresh(DayCap::Unmetered, dl(10)).await;
        let key = WorkKey::from(Uuid::new_v4());
        let ran = Arc::new(AtomicBool::new(false));
        e.l.script(Script::FailNext { op: Op::OpenCap, fault: LedgerFault::Unavailable });
        let r2 = ran.clone();
        let r = a.with_work(&key, move |_s| async move { r2.store(true, Ordering::SeqCst) }).await;
        assert!(matches!(r, Err(CapError::Ledger(_))), "{r:?}");
        assert!(!ran.load(Ordering::SeqCst));
        let ok = a.with_work(&key, |s| async move { pay_now(&s, D1, RC::Stated(c(1))).await.is_ok() }).await;
        assert!(matches!(ok, Ok(ref c) if c.value), "{ok:?}");
    }

    /// FailAfterCommit on the open: a lost reply is ambiguous by nature, and the contract says so
    /// (`CapError::Ledger`: `f` did not run, the open MAY have committed). The key then reads
    /// `KeyInUse` until the app's sweep seals it, and the attempt goes on under a NEW key.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn open_cap_lost_ack_is_ambiguous_and_recoverable() {
        let e = fake_env();
        let (_p, _k, a) = e.fresh(DayCap::Unmetered, dl(10)).await;
        let key = WorkKey::from(Uuid::new_v4());
        e.l.script(Script::FailAfterCommit { op: Op::OpenCap, fault: LedgerFault::Unavailable });
        let r = a.with_work(&key, |_s| async { 0u8 }).await;
        assert!(matches!(r, Err(CapError::Ledger(_))), "{r:?}");
        let again = a.with_work(&key, |_s| async { 0u8 }).await;
        assert!(matches!(again, Err(CapError::KeyInUse)), "{again:?}");
        assert_eq!(e.l.seal_swept(&key).await.unwrap(), Applied::Now);
        let sealed = a.with_work(&key, |_s| async { 0u8 }).await;
        assert!(matches!(sealed, Err(CapError::Sealed { .. })), "{sealed:?}");
        let fresh = a.with_work(&WorkKey::from(Uuid::new_v4()), |_s| async { 0u8 }).await;
        assert!(fresh.is_ok(), "{fresh:?}");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn sweep_lost_acks_are_idempotent() {
        let e = fake_env();
        let (p, k, a) = e.fresh(DayCap::Unmetered, dl(10)).await;
        let live = begin(&a).await;
        let m = live.meter();
        let gate = Arc::new(Semaphore::new(0));
        let h = gated(&live.spend, D1, &gate, RC::Stated(c(10)));
        e.in_flight(m, dl(1)).await;
        e.l.script(Script::FailAfterCommit { op: Op::SealSwept, fault: LedgerFault::Unavailable });
        assert!(e.l.seal_swept(&m).await.is_err());
        assert_eq!(e.l.seal_swept(&m).await.unwrap(), Applied::Already);
        e.advance(Duration::from_secs(100));
        let floor = Duration::from_secs(60);
        let lim = nz(5);
        e.l.script(Script::FailAfterCommit { op: Op::CloseAbandoned, fault: LedgerFault::Unavailable });
        assert!(e.l.close_abandoned(Abandon::Caps(&[m]), floor, lim).await.is_err());
        let s = e.l.close_abandoned(Abandon::Caps(&[m]), floor, lim).await.unwrap();
        assert_eq!(s.closed, 0, "the hold was already closed by the lost-ack sweep");
        e.clean(p, k, &[m]).await;
        gate.add_permits(1);
        h.await.unwrap().unwrap();
        let _ = live.end().await;
    }

    /// Faults on reads are typed, never zeros.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn read_faults_are_errors_not_zeros() {
        let e = fake_env();
        let (p, k, a) = e.fresh(DayCap::Unmetered, dl(10)).await;
        let live = begin(&a).await;
        pay_now(&live.spend, D1, RC::Stated(c(10))).await.unwrap();
        sum_becomes("settled", || async { e.l.spend(Scope::Cap(live.key)).await.unwrap() }, fin(c(10), Usd::ZERO)).await;
        for op in [Op::Spend, Op::Admission, Op::Today, Op::Audit, Op::Overrun, Op::StaleOpenMeters] {
            e.l.script(Script::FailNext { op, fault: LedgerFault::Unavailable });
        }
        assert!(e.l.spend(Scope::Cap(live.key)).await.is_err());
        assert!(e.l.admission(Scope::Cap(live.meter())).await.is_err());
        assert!(e.l.today(p.into()).await.is_err());
        assert!(e.l.audit(Scope::Cap(live.meter())).await.is_err());
        assert!(e.l.overrun(&live.meter()).await.is_err());
        let floor = Duration::from_secs(1);
        assert!(e.l.stale_open_meters(floor, Page { limit: nz(1), after: None }).await.is_err());
        assert_eq!(exact_of(e.l.spend(Scope::Cap(live.key)).await.unwrap()), c(10));
        let _ = live.end().await;
        let _ = k;
    }

    // ----- pure value types -----

    #[test]
    fn usd_extremes() {
        let max = i64::MAX as u64;
        assert_eq!(Usd::from_micro_usd(max).unwrap().micro_usd(), (i64::MAX as u64));
        assert_eq!(Usd::from_micro_usd(max + 1), Err(UsdError::TooLarge));
        assert_eq!(Usd::from_micro_usd(u64::MAX), Err(UsdError::TooLarge));
        assert_eq!(Usd::parse("9223372036854.775807").unwrap().micro_usd(), (i64::MAX as u64));
        assert_eq!(Usd::parse("9223372036854.775808"), Err(UsdError::TooLarge));
        assert_eq!(Usd::parse("9223372036855"), Err(UsdError::TooLarge));
        assert_eq!(Usd::parse("99999999999999999999999999999999"), Err(UsdError::TooLarge));
        assert_eq!(Usd::parse("0.0000001"), Err(UsdError::TooPrecise));
        assert_eq!(Usd::parse("0.000001").unwrap().micro_usd(), 1);
        assert_eq!(Usd::parse("$100").unwrap(), dl(100));
        assert_eq!(Usd::parse("100").unwrap(), dl(100));
        assert_eq!(Usd::parse("0").unwrap(), Usd::ZERO);
        for bad in ["", " ", "abc", "-1", "-0.5", "1e3", "1,000", "$", "1.2.3", "NaN", "inf", "0x10", "+1"] {
            assert!(Usd::parse(bad).is_err(), "{bad:?} parsed as {:?}", Usd::parse(bad));
        }
        let m = Usd::from_micro_usd(max).unwrap();
        assert_eq!(m.checked_add(Usd::from_micro_usd(1).unwrap()), None);
        assert_eq!(m.checked_add(Usd::ZERO), Some(m));
        assert_eq!(Usd::ZERO.checked_sub(Usd::from_micro_usd(1).unwrap()), None);
        assert_eq!(m.checked_sub(m), Some(Usd::ZERO));
        assert_eq!(checked_sum([]), Some(Usd::ZERO));
        assert_eq!(checked_sum([m, Usd::from_micro_usd(1).unwrap()]), None);
        assert_eq!(checked_sum([m, Usd::ZERO, Usd::ZERO]), Some(m));
        assert_eq!(Usd::dollars(u32::MAX).micro_usd(), u64::from(u32::MAX) * 1_000_000);
        assert_eq!(Usd::cents(u32::MAX).micro_usd(), u64::from(u32::MAX) * 10_000);
        assert!(Usd::dollars(1) < Usd::dollars(2) && Usd::ZERO < Usd::from_micro_usd(1).unwrap());
    }

    #[test]
    fn usd_display_and_roundtrip() {
        assert_eq!(Usd::ZERO.to_string(), "$0.00");
        assert_eq!(Usd::parse("0.005").unwrap().to_string(), "$0.005");
        assert_eq!(Usd::parse("0.00002").unwrap().to_string(), "$0.00002");
        assert_eq!(dl(1).to_string(), "$1.00");
        assert_eq!(Usd::parse("1234.5678").unwrap().to_string(), "$1234.5678");
        let mut n: u64 = 1;
        let mut samples = vec![0u64, 1, 9, 10, 99, 100, 999_999, 1_000_000, 1_000_001, 12_345_678, i64::MAX as u64, i64::MAX as u64 - 1];
        while n < i64::MAX as u64 / 7 {
            samples.push(n);
            samples.push(n - 1);
            samples.push(n + 1);
            n *= 7;
        }
        for s in samples {
            let u = Usd::from_micro_usd(s).unwrap();
            let shown = u.to_string();
            assert_eq!(Usd::parse(&shown), Ok(u), "{s} displayed as {shown} does not parse back");
        }
    }

    #[test]
    fn ids_and_values() {
        // minted keys round-trip, nothing else does, not even a one-bit tweak
        let mut seen = HashSet::new();
        for _ in 0..300 {
            let id = ReservationId::for_new_row();
            assert!(seen.insert(id));
            assert_eq!(ReservationId::from_uuid(id.uuid()), Ok(id));
        }
        assert_eq!(ReservationId::from_uuid(Uuid::nil()), Err(BadValue::Nil));
        assert_eq!(ReservationId::from_uuid(Uuid::new_v4()), Err(BadValue::NotMinted));
        assert_eq!(ReservationId::from_uuid(Uuid::max()), Err(BadValue::NotMinted));
        assert_eq!(ReservationId::from_uuid(Uuid::from_u128(1)), Err(BadValue::NotMinted));
        assert_eq!(ReservationId::from_uuid(Uuid::NAMESPACE_DNS), Err(BadValue::NotMinted));
        let id = ReservationId::for_new_row();
        for bit in 0..128 {
            let flipped = Uuid::from_u128(id.uuid().as_u128() ^ (1u128 << bit));
            assert_eq!(ReservationId::from_uuid(flipped), Err(BadValue::NotMinted), "flipping bit {bit} still passes from_uuid");
        }
        // checked constructors
        assert_eq!(Cap::new(Usd::ZERO), Err(BadValue::Zero));
        assert_eq!(Cap::new(dl(1)).unwrap().usd(), dl(1));
        assert!(Cap::new(Usd::from_micro_usd(1).unwrap()).is_ok());
        assert!(std::num::NonZeroU32::new(0).is_none());
        assert_eq!(nz(u32::MAX).get(), u32::MAX);
        assert_eq!(ReplayId::from_uuid(Uuid::nil()), Err(BadValue::Nil));
        assert!(Price::new(Usd::ZERO).is_err());
        // identity is derived and deterministic, one uuid is never two kinds of id
        let n = N(Uuid::new_v4());
        assert_eq!(Payer::of(&n), Payer::of(&n));
        assert_eq!(AllowanceKey::of(&n), AllowanceKey::of(&n));
        assert_eq!(IdemKey::of(&n), IdemKey::of(&n));
        assert_ne!(IdemKey::of(&n), IdemKey::of(&N(Uuid::new_v4())));
        assert_ne!(Payer::of(&n), Payer::of(&N(Uuid::new_v4())));
        let kinds = [Payer::of(&n).uuid(), AllowanceKey::of(&n).uuid()];
        assert_ne!(kinds[0], kinds[1], "a payer and an allowance key share a uuid");
        assert_ne!(IdemKey::of(&n).as_str(), AllowanceKey::of(&n).uuid().to_string());
        let nil = N(Uuid::nil());
        assert_ne!(Payer::of(&nil).uuid(), Uuid::nil());
        assert_ne!(AllowanceKey::of(&nil).uuid(), Uuid::nil());
        assert!(!IdemKey::of(&nil).as_str().is_empty());
        let max = N(Uuid::max());
        assert_ne!(Payer::of(&max), Payer::of(&nil));
        assert_ne!(Payer::named("x").uuid(), AmbientPayer::named("x").uuid());
        assert_ne!(Payer::named("x").uuid(), Payer::named("y").uuid());
        assert_eq!(Payer::named("x"), Payer::named("x"));
        assert_eq!(AmbientPayer::named("x"), AmbientPayer::named("x"));
        assert_eq!(wk_named("a"), wk_named("a"));
        assert_ne!(wk_named("a"), wk_named("b"));
        assert_ne!(wk_named("a").uuid(), AllowanceKey::named("a").uuid());
        let u = Uuid::new_v4();
        assert_eq!(WorkKey::from(u), WorkKey::from(u));
        assert_ne!(WorkKey::from(u).uuid(), u, "a work key is derived, never the uuid it was given");
        assert_ne!(WorkKey::from(u), WorkKey::from(Uuid::new_v4()));
        assert_eq!(AllowanceKey::named("z"), AllowanceKey::named("z"));
        assert_eq!(Payer::of(&n).uuid(), Payer::of(&n).uuid());
    }

    #[test]
    fn day_edges() {
        assert_eq!(Day::from_ymd(2026, 2, 30), None);
        assert_eq!(Day::from_ymd(2026, 2, 29), None);
        assert!(Day::from_ymd(2024, 2, 29).is_some());
        assert_eq!(Day::from_ymd(2026, 13, 1), None);
        assert_eq!(Day::from_ymd(2026, 0, 1), None);
        assert_eq!(Day::from_ymd(2026, 1, 0), None);
        assert_eq!(Day::from_ymd(2026, 1, 1).unwrap().pred(), Day::from_ymd(2025, 12, 31));
        assert_eq!(Day::from_ymd(2024, 3, 1).unwrap().pred(), Day::from_ymd(2024, 2, 29));
        assert_eq!(Day::from_ymd(2100, 3, 1).unwrap().pred(), Day::from_ymd(2100, 2, 28));
        assert_eq!(Day::from_ymd(2000, 3, 1).unwrap().pred(), Day::from_ymd(2000, 2, 29));
        let first = Day::from_ymd(-262_143, 1, 1).expect("chrono's first day");
        assert_eq!(first.pred(), None, "pred at the start of the calendar must be None");
        assert_eq!(Day::from_ymd(i32::MAX, 1, 1), None);
        let d = Day::from_ymd(2026, 5, 17).unwrap();
        assert_eq!(d.pred().unwrap().date(), chrono::NaiveDate::from_ymd_opt(2026, 5, 16).unwrap());
        assert!(d.pred().unwrap() < d);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn fake_clock_drives_day_not_wall_clock() {
    // the ledger's today follows the injected clock, even a clock far in the past or future
    for y in [1999, 2026, 2100] {
        let clock = FakeClock::at(Utc.with_ymd_and_hms(y, 12, 31, 23, 59, 59).unwrap());
        let amb = AmbientPayer::named("brk-clock");
        let l = FakeLedger::new(clock.clone()).ambient_payer(amb, DayCap::Unmetered);
        let t = l.today(amb.into()).await.unwrap();
        assert_eq!(t.day, Day::from_ymd(y, 12, 31).unwrap());
        clock.advance(Duration::from_secs(1));
        let t = l.today(amb.into()).await.unwrap();
        assert_eq!(t.day, Day::from_ymd(y + 1, 1, 1).unwrap());
        assert_eq!(t.resets_at, Utc.with_ymd_and_hms(y + 1, 1, 2, 0, 0, 0).unwrap());
    }
}

/// `Usd::checked_sum` was cut (weight audit rev 21): it is a fold of `checked_add`, so the overflow
/// properties below are the same properties of `checked_add`, kept here as a local fold.
fn checked_sum(it: impl IntoIterator<Item = Usd>) -> Option<Usd> {
    it.into_iter().try_fold(Usd::ZERO, |a, b| a.checked_add(b))
}

/// A work key with a stable name, for scenarios that must meet the same attempt again. An app mints
/// work keys from a fresh uuid (`WorkKey::from`); the name-taking constructor was cut (weight audit).
pub(crate) fn wk_named(name: &str) -> WorkKey {
    WorkKey::from(Uuid::new_v5(&Uuid::NAMESPACE_OID, name.as_bytes()))
}
