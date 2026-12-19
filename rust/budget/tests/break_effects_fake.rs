//! Attacker B: effects, cost and crashes, black-box against `FakeLedger`. Every test names the
//! contract sentence it leans on; a red test is budget breaking its own guarantee.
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

use std::panic::AssertUnwindSafe;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use budget::fakes::{
    test_allowance_key, test_key, test_payer, FakeClock, FakeLedger, Op, Script, StoredCharge,
};
use budget::ledger::{
    Allowance, AllowanceKey, AmbientPayer, AnyPayer, CancelCheck, CapLedger, Charge, Day, DayCap,
    DayReads, ReadError, Reads, Scope, WorkKey,
};
use budget::{
    Billed, CallCost, MeteredReply, Effect, ErrCost, FailCost, Hold, HoldError, LedgerFault,
    Limit, Metered, MeteredErr, MissFactor, Misuse, NotActedOn, Once, PayError, Price, Prior, Repeatable,
    ReservationId, Spend, Split, Spent, Stopped, Sum, Undecided, Usd, UsdError,
};
use chrono::TimeZone;
use futures_util::FutureExt;
use uuid::Uuid;

const PRICE: Price = Price::lit("0.005");
/// A vendor's documented refusal: the only way to a free error.
const REFUSED: NotActedOn = NotActedOn::documented("test vendor", "break_effects: a refusal that did nothing");
const HOLD_MICRO: u64 = 5_000;

/// The hold `PRICE` is declared as: what `Charge::Unknown { bound }` must read back.
fn flat() -> Hold {
    Hold::from(PRICE)
}

fn u(s: &str) -> Usd {
    Usd::parse(s).unwrap()
}

// ---- reply and error types the attacker's "organ" owns ---------------------------------------

#[derive(Debug, Clone, Copy)]
enum C {
    Cost(CallCost),
    Panic,
}
#[derive(Debug, Clone, Copy)]
enum F {
    Cost(FailCost),
    Panic,
}

/// An Effect reply (a side effect: pay_once).
#[derive(Debug)]
struct Eff(C);
impl Metered for Eff {
    type Kind = Effect;
    fn cost(&self) -> CallCost {
        match self.0 {
            C::Cost(c) => c,
            C::Panic => panic!("attacker: Eff::cost() panics"),
        }
    }
}
/// A Repeatable reply (a read: pay).
#[derive(Debug)]
struct Rd(C);
impl Metered for Rd {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        match self.0 {
            C::Cost(c) => c,
            C::Panic => panic!("attacker: Rd::cost() panics"),
        }
    }
}
#[derive(Debug)]
struct Bad(F);
impl MeteredErr for Bad {
    fn cost(&self) -> FailCost {
        match self.0 {
            F::Cost(c) => c,
            F::Panic => panic!("attacker: Bad::cost() panics"),
        }
    }
}

type ER = Result<Eff, Bad>;
type RR = Result<Rd, Bad>;

fn eff_ok(c: CallCost) -> ER {
    Ok(Eff(C::Cost(c)))
}
fn rd_ok(c: CallCost) -> RR {
    Ok(Rd(C::Cost(c)))
}
fn err(c: FailCost) -> Bad {
    Bad(F::Cost(c))
}

// ---- rigs -------------------------------------------------------------------------------------

fn clock() -> FakeClock {
    FakeClock::at(chrono::Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap())
}

/// A capped payer, one allowance; attempts are `with_work` under fresh WorkKeys.
struct Rig {
    fake: FakeLedger,
    akey: AllowanceKey,
    allowance: Allowance,
}
impl Rig {
    async fn new(cap: Usd) -> Self {
        let payer = test_payer();
        let fake = FakeLedger::new(clock()).capped_payer(payer, DayCap::Unmetered);
        let akey = test_allowance_key();
        let allowance = fake.allowance(payer, &akey, cap).await.unwrap();
        Rig { fake, akey, allowance }
    }
    async fn sum(&self) -> Sum {
        self.fake.flush().await;
        self.fake
            .spend(Scope::Allowance(self.akey))
            .await
            .unwrap()
            .sum()
    }
    async fn counted(&self) -> u64 {
        self.fake.flush().await;
        self.fake
            .admission(Scope::Allowance(self.akey))
            .await
            .unwrap()
            .counted
            .at_most().micro_usd()
    }
}

/// An ambient payer (day cap only).
struct Amb {
    fake: FakeLedger,
    payer: AmbientPayer,
    spend: Spend,
}
impl Amb {
    fn new() -> Self {
        Self::with_cancel(CancelCheck::never())
    }
    fn with_cancel(c: CancelCheck) -> Self {
        let payer = AmbientPayer::named("attacker-b");
        let fake = FakeLedger::new(clock()).ambient_payer(payer, DayCap::Unmetered);
        let spend = fake.ambient(payer, c);
        Amb { fake, payer, spend }
    }
    async fn sum(&self) -> Sum {
        self.fake.flush().await;
        self.sum_now().await
    }
    async fn sum_now(&self) -> Sum {
        self.fake.today(AnyPayer::from(self.payer)).await.unwrap().buckets.sum()
    }
    async fn counted(&self) -> u64 {
        self.fake.flush().await;
        self.counted_now().await
    }
    async fn counted_now(&self) -> u64 {
        let t = self.fake.today(AnyPayer::from(self.payer)).await.unwrap();
        self.fake
            .admission(Scope::PayerDay { payer: AnyPayer::from(self.payer), day: t.day })
            .await
            .unwrap()
            .counted
            .at_most().micro_usd()
    }
}

fn assert_open_unknown(s: Sum, n_unknown: u64, min_ceiling: u64) {
    match s {
        Sum::Open { floor, ceiling, unknown_calls, .. } => {
            assert_eq!(unknown_calls, n_unknown, "{s:?}");
            assert!(ceiling.at_most().micro_usd() >= min_ceiling, "ceiling below the hold: {s:?}");
            assert!(floor.at_least().micro_usd() <= ceiling.at_most().micro_usd(), "{s:?}");
        }
        Sum::Final { .. } => panic!("an unknown call read as Final (counted as zero?): {s:?}"),
    }
    assert!(s.exact().is_none(), "exact() must be None while anything is unknown: {s:?}");
    assert!(!s.is_confirmed(), "{s:?}");
}

fn assert_final(s: Sum, total: u64, listed: u64) {
    match s {
        Sum::Final { total: t, listed: l } => {
            assert_eq!(t.micro_usd(), total, "{s:?}");
            assert_eq!(l.micro_usd(), listed, "{s:?}");
        }
        Sum::Open { .. } => panic!("expected Final, got {s:?}"),
    }
    assert_eq!(s.exact().map(Usd::micro_usd), Some(total));
}

async fn wait_for(what: &str, f: impl Fn() -> bool) {
    for _ in 0..15000 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    panic!("timed out waiting for: {what}");
}

fn skipped(o: Once<Eff>) -> budget::Skipped {
    match o.sent() {
        Err(s) => s,
        Ok(b) => panic!("expected Skipped, the call ran: {:?}", b.paid_ref),
    }
}

/// One `pay_once` that counts its dispatches.
async fn once_counted(
    spend: &Spend,
    key: ReservationId,
    price: Price,
    n: &Arc<AtomicU32>,
    result: impl FnOnce() -> ER + Send + 'static,
) -> Result<Once<Eff>, PayError<Bad>> {
    let n = n.clone();
    spend
        .pay_once(key, price, move || async move {
            n.fetch_add(1, Ordering::SeqCst);
            tokio::task::yield_now().await;
            tokio::time::sleep(Duration::from_millis(1)).await;
            result()
        })
        .await
}

// =================================================================================================
// (1) PAID TWICE
// =================================================================================================

/// Contract: "under one id at most one dispatch, concurrent or sequential".
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn once_race_ambient_dispatches_exactly_once() {
    let amb = Amb::new();
    let key = test_key();
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for _ in 0..64 {
        let (s, n) = (amb.spend.clone(), n.clone());
        hs.push(tokio::spawn(async move {
            once_counted(&s, key, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await
        }));
    }
    let (mut sent, mut skipped_n) = (0, 0);
    for h in hs {
        match h.await.unwrap().unwrap() {
            Once::Sent(_) => sent += 1,
            Once::Skipped(s) => {
                skipped_n += 1;
                assert!(
                    matches!(
                        s.prior,
                        Prior::Undecided(Undecided::InFlight) | Prior::Billed(_) | Prior::Undecided(Undecided::Unclaimed(_))
                    ),
                    "a live or finished Ok call under the key read {:?}",
                    s.prior
                );
            }
        }
    }
    assert_eq!(n.load(Ordering::SeqCst), 1, "closure ran more than once under one key");
    assert_eq!((sent, skipped_n), (1, 63));
    assert_final(amb.sum().await, 4_000, 0);
    let rows: Vec<_> = amb.fake.reservations().into_iter().filter(|r| r.id == key).collect();
    assert_eq!(rows.len(), 1);
    // after the dust: the key reads Billed(stated)
    let again = skipped(
        amb.spend.pay_once(key, PRICE, || async { eff_ok(CallCost::free()) }).await.unwrap(),
    );
    assert_eq!(again.prior, Prior::Billed(u("0.004")));
    amb.fake.assert_consistent();
}

/// Same race, with every racer asking a DIFFERENT hold ("whatever its hold").
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn once_race_with_different_holds_still_one_dispatch() {
    let amb = Amb::new();
    let key = test_key();
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for i in 0..32u32 {
        let (s, n) = (amb.spend.clone(), n.clone());
        hs.push(tokio::spawn(async move {
            let price = Price::new(Usd::from_micro_usd(1_000 + u64::from(i) * 37).unwrap()).unwrap();
            once_counted(&s, key, price, &n, || eff_ok(CallCost::stated(u("0.0009")))).await
        }));
    }
    for h in hs {
        let _ = h.await.unwrap().unwrap();
    }
    assert_eq!(n.load(Ordering::SeqCst), 1);
    assert_final(amb.sum().await, 900, 0);
}

/// Same key from many attempts (fresh WorkKey each) of ONE allowance, raced: a replay, never a dispatch
/// ("a key retried by a LATER attempt of the same allowance is a replay").
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn once_race_across_attempts_of_one_allowance() {
    let rig = Rig::new(Usd::dollars(10)).await;
    let key = test_key();
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for _ in 0..12 {
        let (a, n) = (rig.allowance.clone(), n.clone());
        hs.push(tokio::spawn(async move {
            let _ = a.with_work(&WorkKey::from(Uuid::new_v4()), |spend| async move {
                let mut inner = vec![];
                for _ in 0..4 {
                    let (s, n) = (spend.clone(), n.clone());
                    inner.push(tokio::spawn(async move {
                        once_counted(&s, key, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await
                    }));
                }
                for h in inner {
                    let r = h.await.unwrap();
                    assert!(r.is_ok(), "no refusal expected: {:?}", r.err().map(|e| format!("{:?}", e.paid_ref())));
                }
            })
            .await
            .unwrap();
        }));
    }
    for h in hs {
        h.await.unwrap();
    }
    assert_eq!(n.load(Ordering::SeqCst), 1, "one key, one dispatch across attempts");
    assert_final(rig.sum().await, 4_000, 0);
}

/// Voided key: every racer that meets it computes the same successor; the retry race dispatches once.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn voided_retry_under_races_to_one_dispatch() {
    let amb = Amb::new();
    let key = test_key();
    // The REAL way to a Voided row: the provider refused with a 4xx.
    let first = amb
        .spend
        .pay_once(key, PRICE, || async { Err::<Eff, _>(err(FailCost::not_acted_on(REFUSED))) })
        .await;
    assert!(matches!(first, Err(PayError::Call { .. })));
    // `pay_once` delivers `PayError::Call` before Step 5 settles the reservation asynchronously;
    // flush so the row has landed as `Voided` before racing 48 replay callers against it.
    amb.fake.flush().await;
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for _ in 0..48 {
        let (s, n) = (amb.spend.clone(), n.clone());
        hs.push(tokio::spawn(async move {
            let sk = match s.pay_once(key, PRICE, || async { eff_ok(CallCost::free()) }).await.unwrap() {
                Once::Skipped(sk) => sk,
                Once::Sent(_) => panic!("a Voided key re-dispatched under the SAME key"),
            };
            let Prior::Voided { retry_under } = sk.prior else {
                panic!("a 422-refused Err must read Voided, got {:?}", sk.prior)
            };
            let r = once_counted(&s, retry_under, PRICE, &n, || eff_ok(CallCost::stated(u("0.003")))).await.unwrap();
            (retry_under, r.sent().is_ok())
        }));
    }
    let mut keys = std::collections::HashSet::new();
    let mut sent = 0;
    for h in hs {
        let (k, s) = h.await.unwrap();
        keys.insert(k);
        sent += usize::from(s);
    }
    assert_eq!(keys.len(), 1, "racers computed different successors");
    assert_eq!(n.load(Ordering::SeqCst), 1, "retry_under dispatched more than once");
    assert_eq!(sent, 1);
    assert!(!keys.contains(&key));
    // The voided row costs nothing; the retry cost 3000.
    assert_final(amb.sum().await, 3_000, 0);
}

/// The Voided state seeded through the engine (`Seeded::Voided`), same race on the paying() payer.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn seeded_voided_retry_race_one_dispatch() {
    let fake = FakeLedger::open();
    let key = test_key();
    fake.seed(key, budget::fakes::Seeded::Voided).await;
    let spend = fake.paying();
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for _ in 0..32 {
        let (s, n) = (spend.clone(), n.clone());
        hs.push(tokio::spawn(async move {
            let sk = skipped(s.pay_once(key, PRICE, || async { eff_ok(CallCost::free()) }).await.unwrap());
            let Prior::Voided { retry_under } = sk.prior else { panic!("{:?}", sk.prior) };
            let _ = once_counted(&s, retry_under, PRICE, &n, || eff_ok(CallCost::stated(u("0.002")))).await.unwrap();
        }));
    }
    for h in hs {
        h.await.unwrap();
    }
    assert_eq!(n.load(Ordering::SeqCst), 1);
}

/// A lost reserve ack (`FailAfterCommit` on Reserve): the row committed, the call never ran, the
/// attempt voids it; every later reader gets Voided and the retry dispatches once.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn lost_reserve_ack_then_retry_chain_dispatches_once() {
    let amb = Amb::new();
    let key = test_key();
    amb.fake.script(Script::FailAfterCommit { op: Op::Reserve, fault: LedgerFault::Unavailable });
    let n = Arc::new(AtomicU32::new(0));
    let r = once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await;
    assert!(
        matches!(r, Err(PayError::Stopped(Stopped::LedgerDown { .. }))),
        "a lost reserve reply must be LedgerDown with the call NOT invoked"
    );
    assert_eq!(n.load(Ordering::SeqCst), 0, "call ran although the reserve ack was lost");
    amb.fake.flush().await;
    // chain: same key until it stops being Voided
    let mut k = key;
    for _ in 0..4 {
        match once_counted(&amb.spend, k, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await.unwrap() {
            Once::Sent(_) => break,
            Once::Skipped(s) => match s.prior {
                Prior::Voided { retry_under } => k = retry_under,
                other => panic!("lost reserve ack left the key reading {other:?}"),
            },
        }
    }
    assert_eq!(n.load(Ordering::SeqCst), 1);
    assert_final(amb.sum().await, 4_000, 0);
}

/// Many racers on ONE key while the first reserve's ack is lost: whatever happens, at most one
/// dispatch per logical call, nobody reads "billed" for an unsent call, and the money is exactly one call.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn reserve_fault_among_racers_never_double_dispatches() {
    let amb = Amb::new();
    let key = test_key();
    amb.fake.script(Script::FailAfterCommit { op: Op::Reserve, fault: LedgerFault::Unavailable });
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for _ in 0..24 {
        let (s, n) = (amb.spend.clone(), n.clone());
        hs.push(tokio::spawn(async move {
            let mut k = key;
            for _ in 0..400 {
                match once_counted(&s, k, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await {
                    Ok(Once::Sent(_)) => return true,
                    Ok(Once::Skipped(sk)) => match sk.prior {
                        Prior::Voided { retry_under } => k = retry_under,
                        Prior::Undecided(Undecided::InFlight) => tokio::time::sleep(Duration::from_millis(10)).await,
                        Prior::Billed(_) => return false,
                        other => panic!("unexpected prior {other:?}"),
                    },
                    Err(PayError::Stopped(Stopped::LedgerDown { .. })) => tokio::time::sleep(Duration::from_millis(5)).await,
                    Err(_) => panic!("unexpected refusal"),
                }
            }
            panic!("never converged")
        }));
    }
    let mut sent = 0;
    for h in hs {
        sent += usize::from(h.await.unwrap());
    }
    assert_eq!(sent, 1);
    assert_eq!(n.load(Ordering::SeqCst), 1);
    assert_final(amb.sum().await, 4_000, 0);
    amb.fake.assert_consistent();
}

/// Contract: a key owned by another allowance is `KeyOwnedElsewhere`, closure never run, no row detail.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn key_owned_elsewhere_other_allowance_other_payer_and_ambient() {
    let payer = test_payer();
    let payer2 = test_payer();
    let amb = AmbientPayer::named("attacker-b-amb");
    let fake = FakeLedger::new(clock())
        .capped_payer(payer, DayCap::Unmetered)
        .capped_payer(payer2, DayCap::Unmetered)
        .ambient_payer(amb, DayCap::Unmetered);
    let (k1, k2, k3) = (test_allowance_key(), test_allowance_key(), test_allowance_key());
    let a1 = fake.allowance(payer, &k1, Usd::dollars(5)).await.unwrap();
    let a2 = fake.allowance(payer, &k2, Usd::dollars(5)).await.unwrap();
    let a3 = fake.allowance(payer2, &k3, Usd::dollars(5)).await.unwrap();
    let key = test_key();
    let n = Arc::new(AtomicU32::new(0));

    let n1 = n.clone();
    let _ = a1.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move {
        let r = once_counted(&s, key, PRICE, &n1, || eff_ok(CallCost::stated(u("0.004")))).await.unwrap();
        assert!(r.sent().is_ok());
    })
    .await
    .unwrap();
    assert_eq!(n.load(Ordering::SeqCst), 1);

    for (name, a) in [("other allowance", &a2), ("other payer", &a3)] {
        let n2 = n.clone();
        let _ = a.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move {
            let r = once_counted(&s, key, PRICE, &n2, || eff_ok(CallCost::free())).await;
            match r {
                Err(PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { key: k }))) => assert_eq!(k, key.uuid()),
                other => panic!("{name}: expected KeyOwnedElsewhere, got ok={}", other.is_ok()),
            }
        })
        .await
        .unwrap();
    }
    // the ambient route is a third owner
    let ambient = fake.ambient(amb, CancelCheck::never());
    let r = once_counted(&ambient, key, PRICE, &n, || eff_ok(CallCost::free())).await;
    assert!(
        matches!(r, Err(PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { .. })))),
        "ambient route reusing a capped key"
    );
    assert_eq!(n.load(Ordering::SeqCst), 1, "a foreign key dispatched");
    // and the reverse: an ambient key used through a capped route
    let key2 = test_key();
    let r = once_counted(&ambient, key2, PRICE, &n, || eff_ok(CallCost::stated(u("0.001")))).await.unwrap();
    assert!(r.sent().is_ok());
    let n3 = n.clone();
    let _ = a1.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move {
        let r = once_counted(&s, key2, PRICE, &n3, || eff_ok(CallCost::free())).await;
        assert!(matches!(r, Err(PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { .. })))));
    })
    .await
    .unwrap();
    assert_eq!(n.load(Ordering::SeqCst), 2);
    // the owner is unharmed: still billed 4000
    let owner = skipped(
        a1.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move {
            s.pay_once(key, PRICE, || async { eff_ok(CallCost::free()) }).await.unwrap()
        })
        .await
        .unwrap()
        .value,
    );
    assert_eq!(owner.prior, Prior::Billed(u("0.004")));
}

/// Racing the SAME key from two different owners: exactly one owner may ever dispatch.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn key_race_between_two_owners_one_dispatch() {
    let payer = test_payer();
    let fake = FakeLedger::new(clock()).capped_payer(payer, DayCap::Unmetered);
    let (k1, k2) = (test_allowance_key(), test_allowance_key());
    let a1 = fake.allowance(payer, &k1, Usd::dollars(5)).await.unwrap();
    let a2 = fake.allowance(payer, &k2, Usd::dollars(5)).await.unwrap();
    let key = test_key();
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for i in 0..16 {
        let (a, n) = (if i % 2 == 0 { a1.clone() } else { a2.clone() }, n.clone());
        hs.push(tokio::spawn(async move {
            a.with_work(&WorkKey::from(Uuid::new_v4()), |s| async move {
                once_counted(&s, key, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await
            })
            .await
            .unwrap()
            .value
        }));
    }
    for h in hs {
        match h.await.unwrap() {
            Ok(_) => {}
            Err(PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { .. }))) => {}
            Err(_) => panic!("unexpected refusal"),
        }
    }
    assert_eq!(n.load(Ordering::SeqCst), 1, "two owners both dispatched under one key");
    fake.assert_consistent();
}

// =================================================================================================
// (2) UNKNOWN COUNTED AS ZERO
// =================================================================================================

async fn pay_rd(spend: &Spend, r: Result<Rd, Bad>) -> Result<Billed<Rd>, PayError<Bad>> {
    spend.pay(PRICE, move || async move { r }).await
}

async fn charge_after(amb: &Amb, r: &Result<Billed<Rd>, PayError<Bad>>) -> Charge {
    let p = match r {
        Ok(b) => b.paid_ref,
        Err(e) => e.paid_ref().expect("a Call error carries its paid_ref"),
    };
    amb.fake.charge_of(p).await
}

/// "stated(ZERO) == unknown()"; "Unknown is never zero": every non-provider-word cost on an Ok reply.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn ok_costs_that_are_not_a_provider_word_stay_counted_at_the_hold() {
    for (name, cost) in [
        ("unknown", CallCost::unknown()),
        ("stated(ZERO)", CallCost::stated(Usd::ZERO)),
        ("stated(from_micro 0)", CallCost::stated(Usd::from_micro_usd(0).unwrap())),
        ("stated(parse 0.000000)", CallCost::stated(u("0.000000"))),
    ] {
        let amb = Amb::new();
        let r = pay_rd(&amb.spend, rd_ok(cost)).await;
        assert!(r.is_ok(), "{name}");
        assert_eq!(charge_after(&amb, &r).await, Charge::Unknown { bound: flat() }, "{name}");
        assert_eq!(amb.counted().await, HOLD_MICRO, "{name}: an unknown call must stay counted at its hold");
        assert_open_unknown(amb.sum().await, 1, HOLD_MICRO);
        amb.fake.assert_consistent();
    }
}

/// Same for the error path: with no vendor proof an error is never free, whatever it was caused by.
/// (There is no constructor from a status code, so a 4xx nobody documented cannot even be written.)
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn err_costs_that_do_not_prove_non_delivery_stay_counted() {
    let cases: Vec<(String, FailCost)> = vec![
        ("unknown".into(), FailCost::unknown()),
        ("stated(ZERO)".into(), FailCost::stated(Usd::ZERO)),
    ];
    for (name, cost) in cases {
        let amb = Amb::new();
        let r = pay_rd(&amb.spend, Err(err(cost))).await;
        assert!(matches!(r, Err(PayError::Call { .. })), "{name}");
        assert_eq!(charge_after(&amb, &r).await, Charge::Unknown { bound: flat() }, "{name} read as free or stated");
        assert_eq!(amb.counted().await, HOLD_MICRO, "{name}");
        assert_open_unknown(amb.sum().await, 1, HOLD_MICRO);
    }
}

/// The ONLY free errors carry a vendor's `NotActedOn` proof, whichever vendor and whatever it cites.
/// They must release the hold and read as $0.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn a_vendor_proof_is_the_only_free_error() {
    for proof in [
        REFUSED,
        NotActedOn::documented("another vendor", "https://example.invalid/errors#4xx"),
        NotActedOn::documented("a third", "its API reference, section on refused requests"),
    ] {
        let amb = Amb::new();
        let r = pay_rd(&amb.spend, Err(err(FailCost::not_acted_on(proof)))).await;
        assert!(matches!(r, Err(PayError::Call { .. })), "{proof:?}");
        assert_eq!(amb.counted().await, 0, "{proof:?} must release the hold");
        assert_final(amb.sum().await, 0, 0);
    }
}

/// An Err with a stated cost settles at that cost, even above the hold (overrun), never as zero.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn err_stated_cost_is_booked() {
    let amb = Amb::new();
    let r = pay_rd(&amb.spend, Err(err(FailCost::stated(u("0.003"))))).await;
    assert!(matches!(r, Err(PayError::Call { .. })));
    assert_eq!(charge_after(&amb, &r).await, Charge::Stated(u("0.003")));
    assert_final(amb.sum().await, 3_000, 0);
}

fn rows_of(fake: &FakeLedger) -> Vec<budget::fakes::ReservationRow> {
    fake.reservations()
}

/// "A panic inside `call`, T::cost(), E::cost() settles the row Unknown": all of them, on pay.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pay_panics_settle_unknown_never_zero() {
    // (a) panic in the async body of call
    // (b) panic in the SYNCHRONOUS prefix of the closure
    // (c) Rd::cost() panics on an Ok reply
    // (d) Bad::cost() panics on an Err
    for which in 0..4 {
        let amb = Amb::new();
        let s = amb.spend.clone();
        let res = AssertUnwindSafe(async move {
            match which {
                0 => s.pay(PRICE, move || async move {
                    if which == 0 {
                        panic!("attacker: panic inside call");
                    }
                    rd_ok(CallCost::free())
                }).await.map(|_| ()),
                1 => s.pay(PRICE, move || {
                    if which == 1 {
                        panic!("attacker: panic in the synchronous prefix");
                    }
                    async move { rd_ok(CallCost::free()) }
                }).await.map(|_| ()),
                2 => s.pay(PRICE, move || async move { Ok::<_, Bad>(Rd(C::Panic)) }).await.map(|_| ()),
                _ => s.pay(PRICE, move || async move { Err::<Rd, _>(Bad(F::Panic)) }).await.map(|_| ()),
            }
        })
        .catch_unwind()
        .await;
        assert!(res.is_err(), "case {which}: the panic must resume in the caller (contract C45)");
        amb.fake.flush().await;
        let rows = rows_of(&amb.fake);
        assert_eq!(rows.len(), 1, "case {which}");
        assert_eq!(rows[0].charge, Some(StoredCharge::Unknown), "case {which}: a panic must settle Unknown, row = {:?}", rows[0]);
        assert_eq!(amb.counted().await, HOLD_MICRO, "case {which}: counted at the hold");
        assert_open_unknown(amb.sum().await, 1, HOLD_MICRO);
        amb.fake.assert_consistent();
    }
}

/// Same four panics through `pay_once`: the key then reads Undecided(Unknown), the closure never re-runs.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pay_once_panics_read_undecided_unknown_and_never_resend() {
    for which in 0..4 {
        let amb = Amb::new();
        let key = test_key();
        let s = amb.spend.clone();
        let res = AssertUnwindSafe(async move {
            match which {
                0 => s.pay_once(key, PRICE, move || async move {
                    if which == 0 {
                        panic!("attacker: panic inside call");
                    }
                    eff_ok(CallCost::free())
                }).await.map(|_| ()),
                1 => s.pay_once(key, PRICE, move || {
                    if which == 1 {
                        panic!("attacker: panic in the synchronous prefix");
                    }
                    async move { eff_ok(CallCost::free()) }
                }).await.map(|_| ()),
                2 => s.pay_once(key, PRICE, move || async move { Ok::<_, Bad>(Eff(C::Panic)) }).await.map(|_| ()),
                _ => s.pay_once(key, PRICE, move || async move { Err::<Eff, _>(Bad(F::Panic)) }).await.map(|_| ()),
            }
        })
        .catch_unwind()
        .await;
        assert!(res.is_err(), "case {which}");
        amb.fake.flush().await;
        let n = Arc::new(AtomicU32::new(0));
        let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
        assert_eq!(n.load(Ordering::SeqCst), 0, "case {which}: re-sent after a panic");
        let ok_shape = match (which, sk.prior) {
            // the reply's cost() panicked after an Ok: no cost recorded -> Unknown; an Err whose cost() panicked: Failed(Unknown)
            (0..=2, Prior::Undecided(Undecided::Unknown { bound })) => bound == flat(),
            (3, Prior::Undecided(Undecided::Failed(ErrCost::Unknown { bound }))) => bound == flat(),
            (3, Prior::Undecided(Undecided::Unknown { bound })) => bound == flat(),
            _ => false,
        };
        assert!(ok_shape, "case {which}: panic must read Undecided(Unknown at the hold), got {:?}", sk.prior);
        assert_eq!(amb.counted().await, HOLD_MICRO, "case {which}");
    }
}

/// A `CancelCheck` that panics: the call is never made.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn cancel_check_panic_never_dispatches() {
    let amb = Amb::with_cancel(CancelCheck::from_fn(|| panic!("attacker: cancel check panics")));
    let n = Arc::new(AtomicU32::new(0));
    let s = amb.spend.clone();
    let n2 = n.clone();
    let res = AssertUnwindSafe(async move {
        s.pay(PRICE, move || async move {
            n2.fetch_add(1, Ordering::SeqCst);
            rd_ok(CallCost::free())
        })
        .await
        .map(|_| ())
    })
    .catch_unwind()
    .await;
    assert!(res.is_err());
    assert_eq!(n.load(Ordering::SeqCst), 0);
    amb.fake.flush().await;
    // either voided (never sent) or unknown (conservative), never a stated/zero-from-nothing
    let rows = rows_of(&amb.fake);
    assert_eq!(rows.len(), 1);
    assert!(matches!(rows[0].charge, Some(StoredCharge::Voided | StoredCharge::Unknown)), "{:?}", rows[0]);
}

type DropCase = (&'static str, Result<CallCost, FailCost>, u64, Option<u64>);

/// "Dropping the caller's future abandons the await, never the reserve, call or settle": the cost
/// of a call whose caller vanished is settled (Unclaimed) at the stated cost, or Unknown, never lost.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn caller_dropped_mid_call_cost_is_still_booked() {
    // (reply cost, expected counted micro, expected Final?)
    let cases: Vec<DropCase> = vec![
        ("ok stated", Ok(CallCost::stated(u("0.004"))), 4_000, Some(4_000)),
        ("ok free", Ok(CallCost::free()), 0, Some(0)),
        ("ok unknown", Ok(CallCost::unknown()), HOLD_MICRO, None),
        ("err stated", Err(FailCost::stated(u("0.003"))), 3_000, Some(3_000)),
        ("err unknown", Err(FailCost::unknown()), HOLD_MICRO, None),
        ("err 504", Err(FailCost::unknown()), HOLD_MICRO, None),
        ("err refused 404", Err(FailCost::not_acted_on(REFUSED)), 0, Some(0)),
    ];
    for (name, outcome, counted, fin) in cases {
        let amb = Amb::new();
        let started = Arc::new(AtomicBool::new(false));
        let gate = Arc::new(tokio::sync::Notify::new());
        let (s, st, g) = (amb.spend.clone(), started.clone(), gate.clone());
        let h = tokio::spawn(async move {
            let _ = s
                .pay(PRICE, move || async move {
                    st.store(true, Ordering::SeqCst);
                    g.notified().await;
                    match outcome {
                        Ok(c) => rd_ok(c),
                        Err(c) => Err(err(c)),
                    }
                })
                .await;
        });
        wait_for("closure start", || started.load(Ordering::SeqCst)).await;
        h.abort();
        let _ = h.await;
        gate.notify_one();
        amb.fake.flush().await;
        assert_eq!(amb.counted().await, counted, "{name}");
        match fin {
            Some(t) => assert_final(amb.sum().await, t, 0),
            None => assert_open_unknown(amb.sum().await, 1, HOLD_MICRO),
        }
        let p = amb.fake.pending();
        assert_eq!((p.settles, p.voids, p.seals, p.in_flight), (0, 0, 0, 0), "{name}");
        amb.fake.assert_consistent();
    }
}

/// The caller of a `pay_once` vanished mid-call: while in flight the key reads InFlight (closure not
/// re-run); once settled it reads Unclaimed(cost) (an Ok nobody took), NEVER Billed and never re-sent.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pay_once_caller_dropped_reads_inflight_then_unclaimed() {
    let amb = Amb::new();
    let key = test_key();
    let started = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (s, st, g) = (amb.spend.clone(), started.clone(), gate.clone());
    let h = tokio::spawn(async move {
        let _ = s
            .pay_once(key, PRICE, move || async move {
                st.store(true, Ordering::SeqCst);
                g.notified().await;
                eff_ok(CallCost::stated(u("0.004")))
            })
            .await;
    });
    wait_for("closure start", || started.load(Ordering::SeqCst)).await;
    h.abort();
    let _ = h.await;
    let n = Arc::new(AtomicU32::new(0));
    let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(sk.prior, Prior::Undecided(Undecided::InFlight));
    gate.notify_one();
    amb.fake.flush().await;
    let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(sk.prior, Prior::Undecided(Undecided::Unclaimed(u("0.004"))), "an Ok nobody took must not read Billed");
    assert_eq!(n.load(Ordering::SeqCst), 0);
    assert_final(amb.sum().await, 4_000, 0);
}

/// Process death while the call is in flight (`crash`): the key reads Unknown at the hold, and the
/// hold stays counted; the call then finishes late: its stated cost replaces the hold (Rule U's one
/// correction), the original caller still gets its reply, a later reader sees Billed.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn crash_mid_call_then_late_settle() {
    let amb = Amb::new();
    let key = test_key();
    let started = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (s, st, g) = (amb.spend.clone(), started.clone(), gate.clone());
    let h = tokio::spawn(async move {
        s.pay_once(key, PRICE, move || async move {
            st.store(true, Ordering::SeqCst);
            g.notified().await;
            eff_ok(CallCost::stated(u("0.004")))
        })
        .await
    });
    wait_for("closure start", || started.load(Ordering::SeqCst)).await;
    amb.fake.crash();
    let n = Arc::new(AtomicU32::new(0));
    let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(sk.prior, Prior::Undecided(Undecided::Unknown { bound: flat() }));
    assert_eq!(amb.counted_now().await, HOLD_MICRO, "a crashed hold stays counted");
    assert_open_unknown(amb.sum_now().await, 1, HOLD_MICRO);
    gate.notify_one();
    let r = h.await.unwrap().unwrap();
    assert!(r.sent().is_ok());
    let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(sk.prior, Prior::Billed(u("0.004")));
    assert_eq!(n.load(Ordering::SeqCst), 0);
    assert_final(amb.sum().await, 4_000, 0);
}

/// Runtime torn down mid-call (the call's task is aborted): the hold stays counted, the row ends
/// Unknown at its hold. Zero is never an answer.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn runtime_shutdown_mid_call_leaves_unknown_at_hold() {
    let fake = FakeLedger::open();
    let spend = fake.cap(Usd::dollars(1));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let started = Arc::new(AtomicBool::new(false));
    let st = started.clone();
    rt.spawn(async move {
        let _ = spend
            .pay(PRICE, move || async move {
                st.store(true, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_secs(3600)).await;
                rd_ok(CallCost::stated(u("0.004")))
            })
            .await;
    });
    wait_for("closure start", || started.load(Ordering::SeqCst)).await;
    rt.shutdown_background();
    fake.flush().await;
    let rows = rows_of(&fake);
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].charge, Some(StoredCharge::Unknown), "{:?}", rows[0]);
    assert_eq!(rows[0].held, u("0.005"));
    let p = fake.pending();
    assert_eq!((p.settles, p.voids, p.seals, p.in_flight), (0, 0, 0, 0));
    fake.assert_consistent();
}

/// "A task aborted at any later point settles that cost (Unclaimed at the stated cost) never Unknown":
/// the call RETURNED (cost known, settle stalled) and then the runtime dies before the settle lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn runtime_shutdown_after_call_returned_books_the_stated_cost() {
    for (name, outcome, want_micro, want_charge) in [
        ("ok stated", Ok(CallCost::stated(u("0.004"))), 4_000u64, StoredCharge::Unclaimed),
        ("err stated", Err(FailCost::stated(u("0.003"))), 3_000, StoredCharge::Unclaimed),
    ] {
        let fake = FakeLedger::open();
        let spend = fake.cap(Usd::dollars(1));
        fake.script(Script::StallBefore(Op::Settle));
        let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
        let returned = Arc::new(AtomicBool::new(false));
        let r2 = returned.clone();
        rt.spawn(async move {
            let _ = spend
                .pay(PRICE, move || async move {
                    r2.store(true, Ordering::SeqCst);
                    match outcome {
                        Ok(c) => rd_ok(c),
                        Err(c) => Err(err(c)),
                    }
                })
                .await;
        });
        wait_for("closure returned", || returned.load(Ordering::SeqCst)).await;
        tokio::time::sleep(Duration::from_millis(5)).await;
        rt.shutdown_background();
        fake.release(Op::Settle);
        fake.flush().await;
        let rows = rows_of(&fake);
        assert_eq!(rows.len(), 1, "{name}");
        assert_eq!(rows[0].charged, Some(u(if want_micro == 4_000 { "0.004" } else { "0.003" })), "{name}: known cost lost, row = {:?}", rows[0]);
        assert!(
            matches!(rows[0].charge, Some(StoredCharge::Unclaimed | StoredCharge::Stated)) && want_charge == StoredCharge::Unclaimed,
            "{name}: {:?}",
            rows[0]
        );
        fake.assert_consistent();
    }
}

/// Outbox dead AND the settle stalled AND the runtime dies: `flush` must not claim the row settled.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn dead_outbox_plus_runtime_shutdown_makes_flush_say_pending() {
    let fake = FakeLedger::open();
    let spend = fake.cap(Usd::dollars(1));
    fake.kill_outbox();
    fake.script(Script::StallBefore(Op::Settle));
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let returned = Arc::new(AtomicBool::new(false));
    let r2 = returned.clone();
    rt.spawn(async move {
        let _ = spend
            .pay(PRICE, move || async move {
                r2.store(true, Ordering::SeqCst);
                rd_ok(CallCost::stated(u("0.004")))
            })
            .await;
    });
    wait_for("closure returned", || returned.load(Ordering::SeqCst)).await;
    tokio::time::sleep(Duration::from_millis(5)).await;
    rt.shutdown_background();
    fake.release(Op::Settle);
    // Two faults at once (the outbox is dead AND the only runtime that could re-submit is gone): the
    // cost cannot land while the process lives. What must hold is that `flush` SAYS so, and that the
    // row stays counted at its hold for the sweep, never silently "settled".
    let flushed = fake.flush_within(Duration::from_millis(30)).await;
    let rows = rows_of(&fake);
    assert_eq!(rows.len(), 1);
    match flushed {
        Err(p) => assert!(p.settles >= 1, "{p:?}"),
        Ok(()) => assert!(rows[0].charged.is_some(), "flush said settled with the row open: {:?}", rows[0]),
    }
}

/// Settle faults with the outbox killed: "a failed settle OR void is re-submitted until the ledger
/// answers ... a hand-off that finds it gone is replaced by the call's own task re-submitting inline".
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn failed_settles_with_dead_outbox_land_the_known_cost() {
    for (name, after_commit) in [("FailNext", false), ("FailAfterCommit", true)] {
        let amb = Amb::new();
        amb.fake.kill_outbox();
        for _ in 0..3 {
            let (op, fault) = (Op::Settle, LedgerFault::Unavailable);
            amb.fake.script(if after_commit { Script::FailAfterCommit { op, fault } } else { Script::FailNext { op, fault } });
        }
        let r = pay_rd(&amb.spend, rd_ok(CallCost::stated(u("0.004")))).await;
        assert!(r.is_ok(), "{name}");
        let within = amb.fake.flush_within(Duration::from_secs(20)).await;
        assert!(within.is_ok(), "{name}: pending forever: {within:?}");
        assert_eq!(charge_after(&amb, &r).await, Charge::Stated(u("0.004")), "{name}");
        assert_final(amb.sum().await, 4_000, 0);
        amb.fake.assert_consistent();
    }
}

/// A faulted settle of an Err with a stated cost, an unknown Ok and a free refusal: each lands.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn failed_settles_each_cost_shape_lands() {
    let shapes: Vec<(&str, Result<CallCost, FailCost>, Option<u64>)> = vec![
        ("err stated", Err(FailCost::stated(u("0.003"))), Some(3_000)),
        ("err refused 422 (void/free)", Err(FailCost::not_acted_on(REFUSED)), Some(0)),
        ("ok unknown", Ok(CallCost::unknown()), None),
        ("ok free", Ok(CallCost::free()), Some(0)),
    ];
    for (name, outcome, fin) in shapes {
        let amb = Amb::new();
        amb.fake.kill_outbox();
        for op in [Op::Settle, Op::Void, Op::Settle, Op::Void] {
            amb.fake.script(Script::FailNext { op, fault: LedgerFault::Unavailable });
        }
        let r = match outcome {
            Ok(c) => pay_rd(&amb.spend, rd_ok(c)).await,
            Err(c) => pay_rd(&amb.spend, Err(err(c))).await,
        };
        assert!(r.is_ok() || matches!(r, Err(PayError::Call { .. })), "{name}");
        assert!(amb.fake.flush_within(Duration::from_secs(20)).await.is_ok(), "{name}");
        match fin {
            Some(t) => {
                assert_eq!(amb.counted().await, t, "{name}");
                assert_final(amb.sum().await, t, 0);
            }
            None => {
                assert_eq!(amb.counted().await, HOLD_MICRO, "{name}");
                assert_open_unknown(amb.sum().await, 1, HOLD_MICRO);
            }
        }
        amb.fake.assert_consistent();
    }
}

/// A lost settle ack on a keyed Ok: the retry reads Billed(stated) and the money is counted once.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pay_once_lost_settle_ack_counts_once_and_reads_billed() {
    let amb = Amb::new();
    let key = test_key();
    amb.fake.script(Script::FailAfterCommit { op: Op::Settle, fault: LedgerFault::Unavailable });
    amb.fake.script(Script::FailNext { op: Op::Settle, fault: LedgerFault::Unavailable });
    let n = Arc::new(AtomicU32::new(0));
    let r = once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await.unwrap();
    assert!(r.sent().is_ok());
    amb.fake.flush().await;
    let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(sk.prior, Prior::Billed(u("0.004")));
    assert_eq!(n.load(Ordering::SeqCst), 1);
    assert_final(amb.sum().await, 4_000, 0);
    amb.fake.assert_consistent();
}

// =================================================================================================
// (3) CANCELLED BEFORE SEND CHARGED
// =================================================================================================

/// "true: the hold is voided, Stopped::Cancelled, $0": closure not run, row Voided, nothing counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn ambient_cancel_before_send_is_a_voided_zero() {
    let flag = Arc::new(AtomicBool::new(true));
    let amb = Amb::with_cancel(CancelCheck::from_fn({
        let flag = flag.clone();
        move || flag.load(Ordering::SeqCst)
    }));
    let n = Arc::new(AtomicU32::new(0));
    for _ in 0..5 {
        let n2 = n.clone();
        let r = amb
            .spend
            .pay(PRICE, move || async move {
                n2.fetch_add(1, Ordering::SeqCst);
                rd_ok(CallCost::stated(u("0.004")))
            })
            .await;
        assert!(matches!(r, Err(PayError::Stopped(Stopped::Cancelled))), "{:?}", r.map(|_| ()).err().map(|e| e.paid_ref()));
    }
    assert_eq!(n.load(Ordering::SeqCst), 0);
    amb.fake.flush().await;
    let rows = rows_of(&amb.fake);
    assert!(rows.iter().all(|r| r.charge == Some(StoredCharge::Voided)), "{rows:?}");
    assert_eq!(amb.counted().await, 0);
    assert_final(amb.sum().await, 0, 0);
    amb.fake.assert_consistent();
}

/// pay_once cancelled: the key reads Voided, the retry (cancel cleared) dispatches once; a replay never polls the check.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn pay_once_cancel_then_retry_under_successor() {
    let flag = Arc::new(AtomicBool::new(true));
    let polls = Arc::new(AtomicU32::new(0));
    let (f2, p2) = (flag.clone(), polls.clone());
    let amb = Amb::with_cancel(CancelCheck::from_fn(move || {
        p2.fetch_add(1, Ordering::SeqCst);
        f2.load(Ordering::SeqCst)
    }));
    let key = test_key();
    let n = Arc::new(AtomicU32::new(0));
    let r = once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await;
    assert!(matches!(r, Err(PayError::Stopped(Stopped::Cancelled))));
    assert_eq!(polls.load(Ordering::SeqCst), 1, "polled once per ambient call");
    amb.fake.flush().await;
    // replay of a cancelled key with the check STILL true: a replay is not polled
    let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(polls.load(Ordering::SeqCst), 1, "the cancel check must not be polled on a replay");
    let Prior::Voided { retry_under } = sk.prior else { panic!("cancelled key read {:?}", sk.prior) };
    flag.store(false, Ordering::SeqCst);
    let r = once_counted(&amb.spend, retry_under, PRICE, &n, || eff_ok(CallCost::stated(u("0.004")))).await.unwrap();
    assert!(r.sent().is_ok());
    assert_eq!(n.load(Ordering::SeqCst), 1);
    amb.fake.flush().await;
    // and a billed key replayed while the flag is true is still Billed, not Cancelled
    flag.store(true, Ordering::SeqCst);
    let sk = skipped(once_counted(&amb.spend, retry_under, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(sk.prior, Prior::Billed(u("0.004")));
    assert_final(amb.sum().await, 4_000, 0);
}

/// "A cancel during an in-flight call is ignored": the call completes and is billed.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn cancel_during_flight_is_ignored() {
    let flag = Arc::new(AtomicBool::new(false));
    let amb = Amb::with_cancel(CancelCheck::from_fn({
        let flag = flag.clone();
        move || flag.load(Ordering::SeqCst)
    }));
    let f2 = flag.clone();
    let r = amb
        .spend
        .pay(PRICE, move || async move {
            f2.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            rd_ok(CallCost::stated(u("0.004")))
        })
        .await
        .unwrap();
    assert_eq!(amb.fake.charge_of(r.paid_ref).await, Charge::Stated(u("0.004")));
    assert_final(amb.sum().await, 4_000, 0);
}

/// Racing cancel: half of 40 ambient calls see a cancel; every cancelled call is a $0 voided row and
/// every dispatched call is accounted; nothing in between.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn cancel_flip_under_load_accounts_every_call() {
    let flag = Arc::new(AtomicBool::new(false));
    let amb = Amb::with_cancel(CancelCheck::from_fn({
        let flag = flag.clone();
        move || flag.load(Ordering::SeqCst)
    }));
    let n = Arc::new(AtomicU32::new(0));
    let mut hs = vec![];
    for i in 0..40 {
        let (s, n, f) = (amb.spend.clone(), n.clone(), flag.clone());
        hs.push(tokio::spawn(async move {
            if i == 20 {
                f.store(true, Ordering::SeqCst);
            }
            s.pay(PRICE, move || async move {
                n.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(Duration::from_millis(2)).await;
                rd_ok(CallCost::stated(u("0.004")))
            })
            .await
            .map(|_| ())
        }));
    }
    let (mut okc, mut cancelled) = (0u64, 0usize);
    for h in hs {
        match h.await.unwrap() {
            Ok(()) => okc += 1,
            Err(PayError::Stopped(Stopped::Cancelled)) => cancelled += 1,
            Err(_) => panic!("unexpected refusal"),
        }
    }
    assert_eq!(u64::from(n.load(Ordering::SeqCst)), okc, "dispatches != Ok replies");
    assert_eq!(okc as usize + cancelled, 40);
    assert_final(amb.sum().await, okc * 4_000, 0);
    assert_eq!(amb.counted().await, okc * 4_000);
}

/// "dropping the `with_work` future ... Spends handed out are refused `Stopped::Cancelled` from the
/// drop on": a leaked Spend after the drop must not dispatch, and must not leave money counted.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn dropped_with_work_future_cancels_leaked_spends() {
    let rig = Rig::new(Usd::dollars(1)).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Spend>();
    let wk = WorkKey::from(Uuid::new_v4());
    let a = rig.allowance.clone();
    let h = tokio::spawn(async move {
        let _ = a
            .with_work(&wk, |spend| async move {
                tx.send(spend.clone()).unwrap();
                // a nested cap's spend leaks too
                let _ = spend
                    .with_cap(Usd::cents(50), |sub| {
                        let tx = tx.clone();
                        async move {
                            tx.send(sub).unwrap();
                            std::future::pending::<()>().await;
                        }
                    })
                    .await;
            })
            .await;
    });
    let outer = rx.recv().await.unwrap();
    let sub = rx.recv().await.unwrap();
    // one call settles BEFORE the drop, so the sums have something in them
    let r = outer.pay(PRICE, || async { rd_ok(CallCost::stated(u("0.004"))) }).await;
    assert!(r.is_ok());
    h.abort();
    let _ = h.await;
    let n = Arc::new(AtomicU32::new(0));
    for (name, s) in [("outer", &outer), ("nested", &sub)] {
        let n2 = n.clone();
        let r = s
            .pay(PRICE, move || async move {
                n2.fetch_add(1, Ordering::SeqCst);
                rd_ok(CallCost::stated(u("0.004")))
            })
            .await;
        assert!(
            matches!(r, Err(PayError::Stopped(Stopped::Cancelled | Stopped::Sealed { .. }))),
            "{name}: a spend whose with_work future was dropped dispatched"
        );
        // and a keyed effect through it
        let n3 = n.clone();
        let r = s
            .pay_once(test_key(), PRICE, move || async move {
                n3.fetch_add(1, Ordering::SeqCst);
                eff_ok(CallCost::stated(u("0.004")))
            })
            .await;
        assert!(matches!(r, Err(PayError::Stopped(Stopped::Cancelled | Stopped::Sealed { .. }))), "{name}: pay_once dispatched");
    }
    assert_eq!(n.load(Ordering::SeqCst), 0);
    assert_final(rig.sum().await, 4_000, 0);
    rig.fake.assert_consistent();
}

// =================================================================================================
// (5) PRIOR STATES THROUGH pay_once
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn prior_table_after_every_failure_shape() {
    let hold = u("0.005");
    let unk = Prior::Undecided(Undecided::Unknown { bound: flat() });
    let failed_unknown = Prior::Undecided(Undecided::Failed(ErrCost::Unknown { bound: flat() }));
    let cases: Vec<(String, Result<CallCost, FailCost>, Prior, u64)> = vec![
        ("ok stated".into(), Ok(CallCost::stated(u("0.004"))), Prior::Billed(u("0.004")), 4_000),
        ("ok free".into(), Ok(CallCost::free()), Prior::Billed(Usd::ZERO), 0),
        ("ok at_price".into(), Ok(CallCost::at_price(PRICE)), Prior::Billed(hold), 5_000),
        ("ok unknown".into(), Ok(CallCost::unknown()), unk, HOLD_MICRO),
        ("ok stated(ZERO)".into(), Ok(CallCost::stated(Usd::ZERO)), unk, HOLD_MICRO),
        ("err stated".into(), Err(FailCost::stated(u("0.003"))), Prior::Undecided(Undecided::Failed(ErrCost::Billed(u("0.003")))), 3_000),
        ("err unknown".into(), Err(FailCost::unknown()), failed_unknown, HOLD_MICRO),
        ("err stated(ZERO)".into(), Err(FailCost::stated(Usd::ZERO)), failed_unknown, HOLD_MICRO),
    ];
    for (name, outcome, want, counted) in cases {
        let amb = Amb::new();
        let key = test_key();
        let n = Arc::new(AtomicU32::new(0));
        let first = match outcome {
            Ok(c) => once_counted(&amb.spend, key, PRICE, &n, move || eff_ok(c)).await,
            Err(c) => once_counted(&amb.spend, key, PRICE, &n, move || Err(err(c))).await,
        };
        match (&outcome, first) {
            (Ok(_), Ok(Once::Sent(_))) | (Err(_), Err(PayError::Call { .. })) => {}
            (_, other) => panic!("{name}: unexpected first result ok={}", other.is_ok()),
        }
        amb.fake.flush().await;
        let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
        assert_eq!(sk.prior, want, "{name}");
        assert_eq!(n.load(Ordering::SeqCst), 1, "{name}: re-dispatched under the same key");
        assert_eq!(amb.counted().await, counted, "{name}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn prior_voided_after_a_proven_refusal_costs_zero_and_retry_is_the_successor() {
    for proof in [REFUSED, NotActedOn::documented("another vendor", "its documented 4xx")] {
        let amb = Amb::new();
        let key = test_key();
        let n = Arc::new(AtomicU32::new(0));
        let r = once_counted(&amb.spend, key, PRICE, &n, move || Err(err(FailCost::not_acted_on(proof)))).await;
        assert!(matches!(r, Err(PayError::Call { .. })));
        amb.fake.flush().await;
        let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
        let Prior::Voided { retry_under } = sk.prior else { panic!("{proof:?} read {:?}", sk.prior) };
        assert_ne!(retry_under, key);
        let sk2 = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
        assert_eq!(sk2.prior, Prior::Voided { retry_under }, "successor must be deterministic");
        assert_eq!(amb.counted().await, 0);
        assert_final(amb.sum().await, 0, 0);
        assert_eq!(n.load(Ordering::SeqCst), 1);
    }
}

/// A key whose call is in flight reads InFlight to everyone; after a crash it reads Unknown{bound}.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn prior_inflight_then_crash_unknown_never_billed() {
    let amb = Amb::new();
    let key = test_key();
    let started = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (s, st, g) = (amb.spend.clone(), started.clone(), gate.clone());
    let h = tokio::spawn(async move {
        s.pay_once(key, PRICE, move || async move {
            st.store(true, Ordering::SeqCst);
            g.notified().await;
            Err::<Eff, _>(err(FailCost::unknown()))
        })
        .await
        .map(|_| ())
    });
    wait_for("start", || started.load(Ordering::SeqCst)).await;
    let n = Arc::new(AtomicU32::new(0));
    let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(sk.prior, Prior::Undecided(Undecided::InFlight));
    amb.fake.crash();
    let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(sk.prior, Prior::Undecided(Undecided::Unknown { bound: flat() }));
    gate.notify_one();
    let r = h.await.unwrap();
    assert!(matches!(r, Err(PayError::Call { .. })));
    amb.fake.flush().await;
    let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    // Rule U: a row a crash closed Unknown keeps that reading; only a late STATED settle corrects it,
    // and an unknown Err carries no new fact. Either way the answer is "do not resend".
    assert_eq!(sk.prior, Prior::Undecided(Undecided::Unknown { bound: flat() }));
}

// =================================================================================================
// (6) LISTED vs STATED
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn listed_money_is_never_confirmed() {
    // list price alone
    let amb = Amb::new();
    let r = pay_rd(&amb.spend, rd_ok(CallCost::at_price(PRICE))).await.unwrap();
    assert_eq!(amb.fake.charge_of(r.paid_ref).await, Charge::Stated(u("0.005")));
    let s = amb.sum().await;
    assert_final(s, 5_000, 5_000);
    assert!(!s.is_confirmed(), "a list price must not read as provider-confirmed");
    assert_eq!(s.listed(), u("0.005"));
    let b = amb.fake.today(AnyPayer::from(amb.payer)).await.unwrap().buckets;
    assert_eq!(b.parts().listed_calls, 1);

    // plus a stated call: total adds, listed stays the list part
    let r = pay_rd(&amb.spend, rd_ok(CallCost::stated(u("0.004")))).await.unwrap();
    let _ = r;
    let s = amb.sum().await;
    assert_final(s, 9_000, 5_000);
    assert!(!s.is_confirmed());

    // stated-only and free-only ARE confirmed
    let amb = Amb::new();
    let _ = pay_rd(&amb.spend, rd_ok(CallCost::stated(u("0.004")))).await.unwrap();
    let _ = pay_rd(&amb.spend, rd_ok(CallCost::free())).await.unwrap();
    let s = amb.sum().await;
    assert_final(s, 4_000, 0);
    assert!(s.is_confirmed());
    let b = amb.fake.today(AnyPayer::from(amb.payer)).await.unwrap().buckets;
    assert_eq!((b.parts().free_calls, b.parts().listed_calls), (1, 0));
}

/// Listed + unknown in one sum: Open, listed carried, floor includes the listed part, ceiling the unknown bound.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn listed_and_unknown_in_one_open_sum() {
    let amb = Amb::new();
    let _ = pay_rd(&amb.spend, rd_ok(CallCost::at_price(PRICE))).await.unwrap();
    let _ = pay_rd(&amb.spend, rd_ok(CallCost::unknown())).await.unwrap();
    match amb.sum().await {
        s @ Sum::Open { floor, ceiling, listed, unknown_calls, open_calls } => {
            assert_eq!(listed, u("0.005"), "{s:?}");
            assert_eq!((unknown_calls, open_calls), (1, 0), "{s:?}");
            assert_eq!(floor.at_least().micro_usd(), 5_000, "{s:?}");
            assert_eq!(ceiling.at_most().micro_usd(), 10_000, "{s:?}");
            assert!(!s.is_confirmed());
            assert_eq!(s.listed(), u("0.005"));
        }
        s => panic!("{s:?}"),
    }
}

/// A caller who vanished must not launder listed money into "confirmed" money.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn listed_survives_a_dropped_caller_and_a_late_settle() {
    // dropped caller
    let amb = Amb::new();
    let started = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (s, st, g) = (amb.spend.clone(), started.clone(), gate.clone());
    let h = tokio::spawn(async move {
        let _ = s
            .pay(PRICE, move || async move {
                st.store(true, Ordering::SeqCst);
                g.notified().await;
                rd_ok(CallCost::at_price(PRICE))
            })
            .await;
    });
    wait_for("start", || started.load(Ordering::SeqCst)).await;
    h.abort();
    let _ = h.await;
    gate.notify_one();
    let s = amb.sum().await;
    assert_final(s, 5_000, 5_000);
    assert!(!s.is_confirmed(), "unclaimed listed money read as confirmed: {s:?}");

    // crash first (row closed Unknown), then the call settles late at its list price
    let amb = Amb::new();
    let key = test_key();
    let started = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (s, st, g) = (amb.spend.clone(), started.clone(), gate.clone());
    let h = tokio::spawn(async move {
        s.pay_once(key, PRICE, move || async move {
            st.store(true, Ordering::SeqCst);
            g.notified().await;
            eff_ok(CallCost::at_price(PRICE))
        })
        .await
        .map(|_| ())
    });
    wait_for("start", || started.load(Ordering::SeqCst)).await;
    amb.fake.crash();
    gate.notify_one();
    h.await.unwrap().unwrap();
    let s = amb.sum().await;
    assert_final(s, 5_000, 5_000);
    assert!(!s.is_confirmed(), "late-settled listed money read as confirmed: {s:?}");
}

/// A foreign read reply carried by MeteredReply::at_price lists too; through a capped attempt the
/// `cap_spent` the app receives says so.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn metered_reply_at_price_is_listed_in_cap_spent() {
    let rig = Rig::new(Usd::dollars(1)).await;
    let capped = rig
        .allowance
        .with_work(&WorkKey::from(Uuid::new_v4()), |spend| async move {
            let r: Result<Billed<MeteredReply<u8>>, PayError<Bad>> =
                spend.pay(PRICE, || async { Ok(MeteredReply::new(7u8, CallCost::at_price(PRICE))) }).await;
            r.unwrap().value.into_inner()
        })
        .await
        .unwrap();
    assert_eq!(capped.value, 7);
    match capped.cap_spent {
        budget::Spent::Sealed(s) => {
            assert_final(s, 5_000, 5_000);
            assert!(!s.is_confirmed());
        }
        budget::Spent::Unread { fault } => panic!("{fault:?}"),
    }
}

// =================================================================================================
// (7) OVERRUN
// =================================================================================================

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn overrun_stated_above_hold_is_booked_in_full_and_stops_the_meter() {
    let rig = Rig::new(Usd::dollars(1)).await;
    let wk = WorkKey::from(Uuid::new_v4());
    let capped = rig
        .allowance
        .with_work(&wk, |spend| async move {
            let r = spend.pay(PRICE, || async { rd_ok(CallCost::stated(u("0.02"))) }).await.unwrap();
            // the next reserve on this meter is refused as Overrun
            let n = Arc::new(AtomicU32::new(0));
            let n2 = n.clone();
            let second = spend
                .pay(PRICE, move || async move {
                    n2.fetch_add(1, Ordering::SeqCst);
                    rd_ok(CallCost::free())
                })
                .await;
            (r.paid_ref, second.map(|_| ()), n.load(Ordering::SeqCst))
        })
        .await
        .unwrap();
    let (pref, second, ran) = capped.value;
    assert_eq!(ran, 0);
    match second {
        Err(PayError::OutOfMoney(e)) => {
            assert_eq!(e.limit, Limit::Overrun);
            assert_eq!(e.limit.name(), "overrun");
        }
        other => panic!("second call after an overrun: {:?}", other.err().map(|e| e.paid_ref())),
    }
    assert_eq!(rig.fake.charge_of(pref).await, Charge::Stated(u("0.02")));
    let rec = rig.fake.overrun(&wk).await.unwrap().expect("overrun recorded");
    assert_eq!(rec.excess, u("0.015"));
    assert_eq!(rig.counted().await, 20_000);
    assert_final(rig.sum().await, 20_000, 0);
    match capped.cap_spent {
        budget::Spent::Sealed(s) => assert_final(s, 20_000, 0),
        budget::Spent::Unread { fault } => panic!("{fault:?}"),
    }
    rig.fake.assert_consistent();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn overrun_through_an_err_and_through_listed_price() {
    // Err stated above hold
    let amb = Amb::new();
    let r = pay_rd(&amb.spend, Err(err(FailCost::stated(u("0.02"))))).await;
    assert!(matches!(r, Err(PayError::Call { .. })));
    assert_final(amb.sum().await, 20_000, 0);
    let t = amb.fake.today(AnyPayer::from(amb.payer)).await.unwrap();
    assert_eq!(t.ambient_overrun, u("0.015"));
    assert_eq!(amb.counted().await, 20_000);

    // listed price above the hold the organ chose: excess booked, still listed
    const SMALL: Price = Price::lit("0.003");
    let amb = Amb::new();
    let r = amb.spend.pay(SMALL, || async { rd_ok(CallCost::at_price(PRICE)) }).await.unwrap();
    let _ = r;
    let s = amb.sum().await;
    assert_final(s, 5_000, 5_000);
    assert_eq!(amb.fake.today(AnyPayer::from(amb.payer)).await.unwrap().ambient_overrun, u("0.002"));
}

/// Concurrent overruns accumulate exactly: excess == sum over the settled calls of (cost - hold).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn concurrent_overruns_accumulate_exactly() {
    let rig = Rig::new(Usd::dollars(50)).await;
    let wk = WorkKey::from(Uuid::new_v4());
    let gate = Arc::new(tokio::sync::Barrier::new(10));
    let capped = rig
        .allowance
        .with_work(&wk, |spend| async move {
            let mut hs = vec![];
            for _ in 0..10 {
                let (s, g) = (spend.clone(), gate.clone());
                hs.push(tokio::spawn(async move {
                    s.pay(PRICE, move || async move {
                        g.wait().await;
                        rd_ok(CallCost::stated(u("0.02")))
                    })
                    .await
                    .is_ok()
                }));
            }
            let mut okn = 0i64;
            for h in hs {
                okn += i64::from(h.await.unwrap());
            }
            okn
        })
        .await;
    let capped = capped.unwrap();
    // the barrier needs all 10 admitted before any settles, so all 10 are admitted
    assert_eq!(capped.value, 10);
    let rec = rig.fake.overrun(&wk).await.unwrap().unwrap();
    assert_eq!(rec.excess.micro_usd(), 10 * 15_000);
    assert_eq!(rig.counted().await, 10 * 20_000);
    assert_final(rig.sum().await, 10 * 20_000, 0);
    rig.fake.assert_consistent();
}

/// Two in-flight calls each stating the largest representable cost. The counters are exact, so both
/// bills are RECORDED: nothing wraps, goes negative or panics a task, and every settle drains (an
/// unsettleable row would stay counted at its hold forever and never read the stated cost). What no
/// read can do is say the total as ONE `Usd`: that is a typed `AmountOutOfRange`, never a clamped or
/// wrapped figure, and `audit` (stored == recomputed) still says the books balance.
async fn two_max(ambient: bool) {
    let max = Usd::from_micro_usd(i64::MAX as u64).unwrap();
    // Both calls are admitted before either settles, so both bills are max.
    let two_pays = |spend: Spend| async move {
        let gate = Arc::new(tokio::sync::Barrier::new(2));
        let mut hs = vec![];
        for _ in 0..2 {
            let (s, g) = (spend.clone(), gate.clone());
            hs.push(tokio::spawn(async move {
                s.pay(PRICE, move || async move {
                    g.wait().await;
                    rd_ok(CallCost::stated(max))
                })
                .await
                .map(|_| ())
            }));
        }
        for h in hs {
            let r = h.await;
            assert!(r.is_ok(), "a pay task PANICKED on two max costs (overflow?)");
        }
    };
    let day = Day::from_ymd(2026, 1, 1).unwrap();
    let out_of_range = |table| ReadError::Ledger(LedgerFault::OutOfRange { table });
    let (fake, counted_of, spend_of, counter_table) = if ambient {
        let a = Amb::new();
        two_pays(a.spend.clone()).await;
        let p = AnyPayer::from(a.payer);
        (a.fake, Scope::PayerDay { payer: p, day }, Scope::PayerDay { payer: p, day }, "payer_day")
    } else {
        let r = Rig::new(max).await;
        let capped = r
            .allowance
            .with_work(&WorkKey::from(Uuid::new_v4()), two_pays)
            .await
            .unwrap();
        // The seal committed and says the family's figure is unsayable; it is not retried for ever.
        assert!(
            matches!(&capped.cap_spent, Spent::Unread { fault } if *fault == LedgerFault::OutOfRange { table: "reservation" }),
            "{:?}",
            capped.cap_spent
        );
        let al = r.akey;
        (r.fake, Scope::Allowance(al), Scope::Allowance(al), "allowance")
    };
    let flushed = fake.flush_within(Duration::from_secs(10)).await;
    assert!(flushed.is_ok(), "ambient={ambient}: settles or seals never drained (overflow?) {flushed:?}");
    fake.assert_consistent();
    assert_eq!(fake.admission(counted_of).await.map(|_| ()), Err(out_of_range(counter_table)), "ambient={ambient}");
    assert_eq!(fake.spend(spend_of).await.map(|_| ()), Err(out_of_range("reservation")), "ambient={ambient}");
    assert_eq!(
        fake.audit(counted_of).await,
        Ok(vec![]),
        "ambient={ambient}: the counters equal the rows, however large"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn two_max_stated_costs_ambient_do_not_wrap_the_counters() {
    two_max(true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn two_max_stated_costs_capped_do_not_wrap_the_counters() {
    two_max(false).await;
}

/// Crash, then the call ends late with a STATED Err cost: it was billed, so it must read Failed(Billed).
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn crash_then_late_err_stated_reads_failed_billed() {
    let amb = Amb::new();
    let key = test_key();
    let started = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (s, st, g) = (amb.spend.clone(), started.clone(), gate.clone());
    let h = tokio::spawn(async move {
        s.pay_once(key, PRICE, move || async move {
            st.store(true, Ordering::SeqCst);
            g.notified().await;
            Err::<Eff, _>(err(FailCost::stated(u("0.003"))))
        })
        .await
        .map(|_| ())
    });
    wait_for("start", || started.load(Ordering::SeqCst)).await;
    amb.fake.crash();
    gate.notify_one();
    assert!(matches!(h.await.unwrap(), Err(PayError::Call { .. })));
    amb.fake.flush().await;
    let n = Arc::new(AtomicU32::new(0));
    let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert_eq!(sk.prior, Prior::Undecided(Undecided::Failed(ErrCost::Billed(u("0.003")))));
    assert_final(amb.sum().await, 3_000, 0);
}

/// Crash, then the call ends late with a refused 4xx: it is provably not done and free; the key must
/// read Voided (and the hold must be released), not stay Unknown for ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn crash_then_late_refused_4xx_reads_voided_and_releases() {
    let amb = Amb::new();
    let key = test_key();
    let started = Arc::new(AtomicBool::new(false));
    let gate = Arc::new(tokio::sync::Notify::new());
    let (s, st, g) = (amb.spend.clone(), started.clone(), gate.clone());
    let h = tokio::spawn(async move {
        s.pay_once(key, PRICE, move || async move {
            st.store(true, Ordering::SeqCst);
            g.notified().await;
            Err::<Eff, _>(err(FailCost::not_acted_on(REFUSED)))
        })
        .await
        .map(|_| ())
    });
    wait_for("start", || started.load(Ordering::SeqCst)).await;
    amb.fake.crash();
    gate.notify_one();
    assert!(matches!(h.await.unwrap(), Err(PayError::Call { .. })));
    amb.fake.flush().await;
    let n = Arc::new(AtomicU32::new(0));
    let sk = skipped(once_counted(&amb.spend, key, PRICE, &n, || eff_ok(CallCost::free())).await.unwrap());
    assert!(matches!(sk.prior, Prior::Voided { .. }), "{:?}", sk.prior);
    assert_eq!(amb.counted().await, 0);
}

/// `with_work` returns while a detached paid call is still in flight: the seal waits `seal_wait`; if it
/// waited long enough the sum is Final with the stated cost; if it expired the sum is OPEN with the hold
/// counted (never Final 0), and the later settle shows up in the cap's figure.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn seal_with_a_call_in_flight_is_final_or_open_never_a_false_zero() {
    for (wait_ms, call_ms) in [(1_000u32, 12u64), (5, 35)] {
        let payer = test_payer();
        let fake = FakeLedger::new(clock())
            .capped_payer(payer, DayCap::Unmetered)
            .seal_wait(nz(wait_ms));
        let akey = test_allowance_key();
        let allowance = fake.allowance(payer, &akey, Usd::dollars(1)).await.unwrap();
        let wk = WorkKey::from(Uuid::new_v4());
        let done = Arc::new(AtomicBool::new(false));
        let d2 = done.clone();
        let capped = allowance
            .with_work(&wk, |spend| async move {
                tokio::spawn(async move {
                    let r = spend
                        .pay(PRICE, move || async move {
                            tokio::time::sleep(Duration::from_millis(call_ms)).await;
                            rd_ok(CallCost::stated(u("0.004")))
                        })
                        .await;
                    d2.store(true, Ordering::SeqCst);
                    r.map(|_| ()).map_err(|e| e.paid_ref())
                });
                // give the detached task time to be admitted
                tokio::time::sleep(Duration::from_millis(4)).await;
            })
            .await
            .unwrap();
        match capped.cap_spent {
            budget::Spent::Sealed(s) => match s {
                Sum::Final { total, .. } => assert_eq!(total.micro_usd(), 4_000, "wait={wait_ms} call={call_ms}: Final sum must include the in-flight call: {s:?}"),
                Sum::Open { floor, ceiling, open_calls, .. } => {
                    assert!(open_calls >= 1 || ceiling.at_most().micro_usd() >= 5_000, "{s:?}");
                    assert!(ceiling.at_most().micro_usd() >= 5_000, "in-flight hold not counted: {s:?}");
                    assert!(floor.at_least().micro_usd() <= 4_000, "{s:?}");
                    assert!(s.exact().is_none());
                }
            },
            budget::Spent::Unread { fault } => panic!("{fault:?}"),
        }
        wait_for("detached call", || done.load(Ordering::SeqCst)).await;
        fake.flush().await;
        let after = fake.spend(Scope::Cap(wk)).await.unwrap().sum();
        assert_final(after, 4_000, 0);
        fake.assert_consistent();
    }
}

// =================================================================================================
// (8) Hold::split and Usd edge cases
// =================================================================================================

fn split_ref(est: u64, miss: u32, enf: u64) -> Result<u64, HoldError> {
    let amount = (u128::from(est) * (1000 + u128::from(miss))).div_ceil(1000) + u128::from(enf);
    if amount > i64::MAX as u128 {
        Err(HoldError::Overflow)
    } else if amount == 0 {
        Err(HoldError::Zero)
    } else {
        Ok(amount as u64)
    }
}

async fn hold_micro(h: Hold) -> u64 {
    let amb = Amb::new();
    let r = amb.spend.pay(h, || async { rd_ok(CallCost::unknown()) }).await;
    let r = r.unwrap_or_else(|e| panic!("hold refused: {:?}", e.paid_ref()));
    // A hold has no accessor, so its number is read where an Unknown call is counted: at its hold.
    assert_eq!(amb.fake.charge_of(r.paid_ref).await, Charge::Unknown { bound: h });
    amb.sum().await.bounds().1.at_most().micro_usd()
}

/// "amount = ceil(estimated x (1000+miss)/1000) + enforced, in u128; Overflow is checked before Zero".
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn hold_split_matches_the_documented_arithmetic() {
    let max = i64::MAX as u64;
    let ests = [0u64, 1, 2, 3, 999, 1000, 1001, 5_000, 123_456_789, max / 2, max / 2 + 1, max];
    let misses = [0u32, 1, 2, 333, 999, 1000, 1001, u32::MAX];
    let enfs = [0u64, 1, 2, 5_000, max - 5_000, max];
    let mut checked = 0;
    for &e in &ests {
        for &m in &misses {
            for &f in &enfs {
                let got = Hold::split(Split {
                    estimated: Usd::from_micro_usd(e).unwrap(),
                    enforced: Usd::from_micro_usd(f).unwrap(),
                    miss: MissFactor::from_per_mille(m),
                });
                let want = split_ref(e, m, f);
                match (got, want) {
                    (Err(g), Err(w)) => assert_eq!(g, w, "est={e} miss={m} enf={f}"),
                    (Ok(h), Ok(w)) => {
                        assert_eq!(hold_micro(h).await as u64, w, "est={e} miss={m} enf={f}");
                        checked += 1;
                    }
                    (g, w) => panic!("est={e} miss={m} enf={f}: got ok={} want {w:?}", g.is_ok()),
                }
            }
        }
    }
    assert!(checked > 50);
}

#[test]
fn hold_split_rounds_up_never_down() {
    // 1 micro with a 0.1% margin is 1.001 micro: must hold 2, not 1
    let h = Hold::split(Split { estimated: Usd::from_micro_usd(1).unwrap(), enforced: Usd::ZERO, miss: MissFactor::from_per_mille(1) });
    assert!(h.is_ok());
    assert_eq!(split_ref(1, 1, 0), Ok(2));
    // zero with zero is Zero; overflow beats zero
    assert_eq!(
        Hold::split(Split { estimated: Usd::ZERO, enforced: Usd::ZERO, miss: MissFactor::from_per_mille(u32::MAX) }).unwrap_err(),
        HoldError::Zero
    );
    let max = Usd::from_micro_usd(i64::MAX as u64).unwrap();
    assert_eq!(
        Hold::split(Split { estimated: max, enforced: Usd::from_micro_usd(1).unwrap(), miss: MissFactor::from_per_mille(0) }).unwrap_err(),
        HoldError::Overflow
    );
}

#[test]
fn usd_parse_hostile_inputs() {
    for bad in [
        "", " ", "$", "-1", "-0", "-0.0", "$-1", "- 1", "1e3", "1E3", "0x10", ".", "..", "1..2", "1.2.3", "1,000", "1_000", "NaN", "inf",
        "-inf", "\u{0663}", "\u{ff11}", "1\u{0}", "$$1", "1$", "abc", "1.0000001", "0.0000001", "9223372036854.775808", "9223372036854775808",
        "99999999999999999999999999", "1e-3",
    ] {
        match Usd::parse(bad) {
            Err(_) => {}
            Ok(v) => panic!("{bad:?} parsed as {v} ({} micro)", v.micro_usd()),
        }
    }
    assert_eq!(Usd::parse("9223372036854.775808").unwrap_err(), UsdError::TooLarge);
    assert_eq!(Usd::parse("9223372036854775808").unwrap_err(), UsdError::TooLarge);
    assert_eq!(Usd::parse("1.0000001").unwrap_err(), UsdError::TooPrecise);
    for good in ["0", "0.000001", "0.005", "$100", "100", "$0.5", "9223372036854.775807"] {
        let v = Usd::parse(good).unwrap_or_else(|e| panic!("{good:?}: {e:?}"));
        assert!(v.micro_usd() <= i64::MAX as u64, "{good}");
    }
    assert_eq!(Usd::parse("9223372036854.775807").unwrap().micro_usd(), (i64::MAX as u64));
    assert_eq!(Usd::parse("0.000001").unwrap().micro_usd(), 1);
    // whatever the grammar says about these, an Ok must fit a column and must round-trip
    for odd in [".5", "1.", "+1", " 1", "1 ", "$ 1", "00.5", "0.50", "1.000000", "1.0000000", "007"] {
        if let Ok(v) = Usd::parse(odd) {
            assert!(v.micro_usd() <= i64::MAX as u64, "{odd:?}");
            assert_eq!(Usd::parse(&v.to_string()).unwrap(), v, "{odd:?}");
        }
    }
}

#[test]
fn usd_arithmetic_is_checked_never_negative() {
    let max = Usd::from_micro_usd(i64::MAX as u64).unwrap();
    let one = Usd::from_micro_usd(1).unwrap();
    let two = Usd::from_micro_usd(2).unwrap();
    assert_eq!(Usd::from_micro_usd(i64::MAX as u64 + 1).unwrap_err(), UsdError::TooLarge);
    assert_eq!(Usd::from_micro_usd(u64::MAX).unwrap_err(), UsdError::TooLarge);
    assert_eq!(max.checked_add(one), None);
    assert_eq!(max.checked_add(Usd::ZERO), Some(max));
    assert_eq!(one.checked_add(max), None);
    assert_eq!(max.checked_add(max), None);
    assert_eq!(one.checked_sub(two), None, "a negative amount must be unrepresentable");
    assert_eq!(Usd::ZERO.checked_sub(one), None);
    assert_eq!(two.checked_sub(one), Some(one));
    assert_eq!(one.checked_sub(one), Some(Usd::ZERO));
    assert_eq!(checked_sum([max, one]), None);
    assert_eq!(checked_sum([one, max]), None);
    assert_eq!(checked_sum([max, Usd::ZERO]), Some(max));
    assert_eq!(checked_sum(std::iter::empty()), Some(Usd::ZERO));
    assert_eq!(checked_sum([one, two, one]), Some(Usd::from_micro_usd(4).unwrap()));
    // many halves of max overflow on the third
    let half = Usd::from_micro_usd(i64::MAX as u64 / 2 + 1).unwrap();
    assert_eq!(checked_sum([half, half, half]), None);
    assert!(Usd::dollars(u32::MAX).micro_usd() > 0);
    assert!(Usd::cents(u32::MAX).micro_usd() > 0);
    assert_eq!(Usd::dollars(u32::MAX).micro_usd(), u64::from(u32::MAX) * 1_000_000);
    assert_eq!(Usd::cents(u32::MAX).micro_usd(), u64::from(u32::MAX) * 10_000);
    assert!(Price::new(Usd::ZERO).is_err());
    assert!(Price::new(max).is_ok());
    assert!(Price::new(one).is_ok());
}

#[test]
fn usd_display_round_trips_and_is_never_signed() {
    for (micro, shown) in [(0u64, "$0.00"), (5_000, "$0.005"), (20, "$0.00002"), (1_000_000, "$1.00"), (1_234_567_800, "$1234.5678")] {
        assert_eq!(Usd::from_micro_usd(micro).unwrap().to_string(), shown);
    }
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    let mut vals = vec![0, 1, 9, 10, 99, 100, 999_999, 1_000_000, 1_000_001, i64::MAX as u64, i64::MAX as u64 - 1];
    for _ in 0..3000 {
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        vals.push(x % (i64::MAX as u64 + 1));
        vals.push((x >> 20) % 100_000_000);
    }
    for v in vals {
        let usd = Usd::from_micro_usd(v).unwrap();
        let s = usd.to_string();
        assert!(!s.contains('-'), "{s}");
        assert_eq!(Usd::parse(&s).unwrap_or_else(|e| panic!("{s}: {e:?}")), usd, "{s}");
    }
}

/// `Usd::checked_sum` was cut (weight audit rev 21): it is a fold of `checked_add`, so the overflow
/// properties below are the same properties of `checked_add`, kept here as a local fold.
fn checked_sum(it: impl IntoIterator<Item = Usd>) -> Option<Usd> {
    it.into_iter().try_fold(Usd::ZERO, |a, b| a.checked_add(b))
}

fn nz(n: u32) -> std::num::NonZeroU32 {
    std::num::NonZeroU32::new(n).unwrap()
}
