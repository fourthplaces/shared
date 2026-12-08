//! C63, C65, C66 (this file) and C67, C68 (`attempts/bounds.rs`): the attempt under an allowance:
//! refusals as values, the fake being the real engine, cancel being a dropped future, and the
//! money bounds of two allowances and of a crash loop.

mod bounds;

use std::future::Future;
use std::marker::PhantomData;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use futures_util::future::{select, Either};
use tokio::sync::{oneshot, Notify};
use uuid::Uuid;

use crate::cap::{Allowance, CapLedger, Spent};
use crate::cost::{Billed, CallCost};
use crate::engine::{Engine, Reserve, Route};
use crate::errors::{
    AllowanceError, CapError, Exhausted, LedgerFault, Limit, NestError, PayError,
    ReadError, Stopped};
use crate::fakes::{FakeLedger, Op, Script};
use crate::ids::{
    AllowanceId, AllowanceKey, AnyPayer, DayCap, MeterId, PaidRef, Payer, SealReason, WorkKey};
use crate::reads::{Applied, Charge, Counted, Reads, Scope};
use crate::spend::Spend;
use crate::usd::Usd;
use crate::util::sent_or_gone;
use crate::Sum;

use super::fixture::{Fixture, Kind};
use super::kit::*;

pub(super) use bounds::{c67, c68};

const FAULT: LedgerFault = LedgerFault::Unavailable;

// ---- shared helpers (the child module uses them too) --------------------------------------------

fn gated(
    gate: &Arc<Notify>,
    runs: &Arc<AtomicUsize>,
    cost: CallCost,
) -> impl FnOnce() -> std::pin::Pin<Box<dyn Future<Output = Result<R, F>> + Send>> + Send + 'static
{
    let (gate, runs) = (gate.clone(), runs.clone());
    move || {
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
            gate.notified().await;
            Ok(R(cost))
        })
    }
}

async fn until(what: &str, f: impl Fn() -> bool) {
    within(what, async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

/// A closure for `with_work` or `with_cap` that only counts that it ran: every refusal must leave it at zero.
fn ran_closure(n: &Arc<AtomicUsize>) -> impl FnOnce(Spend) -> std::future::Ready<()> + Send {
    let n = n.clone();
    move |_spend| {
        n.fetch_add(1, Ordering::SeqCst);
        std::future::ready(())
    }
}

/// One unit of money with no attempt opened yet.
struct Money {
    payer: Payer,
    akey: AllowanceKey,
    aid: AllowanceId,
    handle: Allowance,
}

async fn money(fx: &Fixture, day: DayCap, cap: Usd) -> Money {
    let payer = fx.capped_payer(day).await;
    money_for(fx, payer, cap).await
}

async fn money_for(fx: &Fixture, payer: Payer, cap: Usd) -> Money {
    let akey = crate::fakes::test_allowance_key();
    let handle = fx.allowance(payer, &akey, cap).await.must();
    Money {
        payer,
        aid: akey.allowance(),
        akey,
        handle,
    }
}

fn fresh_key() -> WorkKey {
    WorkKey::from(Uuid::new_v4())
}

async fn counted(fx: &Fixture, of: Counted) -> Usd {
    fx.ledger.admission_at(of).await.must().counted.at_most()
}

async fn unconfirmed(fx: &Fixture, of: Counted) -> Usd {
    fx.ledger.admission_at(of).await.must().unconfirmed
}

async fn no_drift(fx: &Fixture, of: Counted) {
    let drifts = fx.ledger.audit_at(of).await.must();
    assert!(drifts.is_empty(), "{of:?} drifted: {drifts:?}");
}

fn day_of(fx: &Fixture, p: Payer) -> Counted {
    Counted::PayerDay(AnyPayer::Capped(p), today(fx))
}

/// A call of `micro` that is billed exactly `micro`: the hold and the cost agree, so the counters
/// move by one known number. `Err` is the refusal, anything else but `Ok` fails the check.
async fn pay_micro(spend: &Spend, micro: i64) -> Result<(), Exhausted> {
    let n = count();
    match spend
        .pay(price(micro), ok_with(CallCost::stated(usd(micro)), &n))
        .await
    {
        Ok(_) => Ok(()),
        Err(PayError::OutOfMoney(e)) => Err(e),
        Err(other) => panic!("expected Ok or OutOfMoney, got {other:?}"),
    }
}

fn refused_at(r: Result<(), Exhausted>, limit: Limit) -> Exhausted {
    match r {
        Err(e) if e.limit == limit => e,
        other => panic!("expected OutOfMoney at {limit:?}, got {other:?}"),
    }
}

/// What a dead attempt leaves behind: its root cap, still open, and the holds it had reserved.
struct Crashed {
    key: WorkKey,
    meter: MeterId,
    holds: Vec<Res>,
}

/// A process that dies mid-attempt: `with_work` opened the key and is parked in the closure, the
/// task is aborted (the future is dropped, nothing seals), and the holds the attempt had reserved
/// stay as they were. Holds are reserved at the engine on the attempt's meter, because a call a
/// `Spend` began would outlive its caller's task and settle; a crash is exactly the case where it
/// never does. `unknown_after` settles the first n of them Unknown, as a sweep or the fake's
/// `crash()` would. `Err` is the refusal when a reserve met a full level.
async fn crash_attempt(
    fx: &Fixture,
    allowance: &Allowance,
    key: WorkKey,
    holds: &[i64],
    unknown_after: usize,
) -> Result<Crashed, Exhausted> {
    let (tx, rx) = oneshot::channel::<()>();
    let task = tokio::spawn({
        let allowance = allowance.clone();
        async move {
            allowance
                .with_work(&key, move |_spend| async move {
                    sent_or_gone(tx.send(()));
                    std::future::pending::<()>().await
                })
                .await
                .map(|_| ())
        }
    });
    within("the attempt never opened", rx).await.must();
    let meter = key.meter();
    let mut made = Vec::new();
    let mut refused = None;
    for micro in holds {
        let id = new_key();
        let h = hold(*micro);
        let (attempt, got) = reserve_raw(fx, &Route::Cap(meter), id, h).await;
        match got.must() {
            Reserve::Admitted(a) => made.push(Res {
                id,
                attempt,
                ticket: a.ticket,
                hold: h,
            }),
            Reserve::Exhausted(e) => {
                refused = Some(e);
                break;
            }
            other => panic!("a crashed attempt's reserve met {other:?}"),
        }
    }
    task.abort();
    match task.await {
        Err(e) if e.is_cancelled() => {}
        other => panic!("the parked attempt should have been aborted, got {other:?}"),
    }
    for r in made.iter().take(unknown_after) {
        settle(fx, r, unknown(None)).await.must();
    }
    match refused {
        Some(e) => Err(e),
        None => Ok(Crashed {
            key,
            meter,
            holds: made,
        }),
    }
}

// ---- C63 ----------------------------------------------------------------------------------------

fn is_error<E: std::error::Error + Send + Sync + 'static>() {}

/// Autoref probe: the inherent method exists only for a type that is an `Error`, so `PayError`
/// (deliberately not one) falls through to the trait's `false`.
struct Probe<T>(PhantomData<T>);
trait NotAnError {
    fn is_error(&self) -> bool {
        false
    }
}
impl<T> NotAnError for Probe<T> {}
impl<T: std::error::Error> Probe<T> {
    fn is_error(&self) -> bool {
        true
    }
}

pub(super) async fn c63(fx: &Fixture) {
    is_error::<AllowanceError>();
    is_error::<CapError>();
    is_error::<NestError>();
    assert!(
        !Probe::<PayError<F>>(PhantomData).is_error(),
        "PayError is deliberately not an Error: a `?` into anyhow would turn out-of-money into a failure"
    );
    assert!(Probe::<CapError>(PhantomData).is_error());

    let ran = count();
    let u = fx.unit(usd(1_000), usd(1_000)).await;
    allowance_arms(fx, &u).await;
    cap_arms(fx, &ran).await;
    nest_arms(fx, &ran).await;
    assert_eq!(seen(&ran), 0, "f ran after a refusal");

    // A refusal wrote nothing: the unit's own allowance is as it was opened, and its number stands.
    assert_eq!(
        counted(fx, Counted::Allowance(u.allowance())).await,
        Usd::ZERO
    );
    assert_eq!(counted(fx, day_of(fx, u.payer)).await, Usd::ZERO);
    let spent = fx
        .ledger
        .spend_at(Counted::Allowance(u.allowance()))
        .await
        .must();
    assert_eq!(spent.parts().reservations, 0);
    let (_a, got) = reserve_raw(fx, &u.route(), new_key(), hold(1_001)).await;
    match got.must() {
        Reserve::Exhausted(e) => {
            assert_eq!(e.limit, Limit::Allowance);
            assert_eq!(e.cap, usd(1_000), "the first cap stands");
        }
        other => panic!("{other:?}"),
    }
}

async fn allowance_arms(fx: &Fixture, u: &super::fixture::Unit) {
    let stranger = crate::fakes::test_payer();
    let akey = crate::fakes::test_allowance_key();
    assert_eq!(
        fx.allowance(stranger, &akey, usd(10)).await.must_err(),
        AllowanceError::UnknownPayer(stranger)
    );
    assert_eq!(
        fx.ledger.admission(Scope::Allowance(akey)).await,
        Err(ReadError::AllowanceNotOpen(akey)),
        "an unknown payer opens nothing"
    );

    let other = fx.capped_payer(DayCap::Unmetered).await;
    assert_eq!(
        fx.allowance(other, &u.akey, usd(1_000)).await.must_err(),
        AllowanceError::OwnerMismatch { existing: u.payer }
    );
    assert_eq!(
        fx.allowance(u.payer, &u.akey, usd(2_000)).await.must_err(),
        AllowanceError::NumbersChanged {
            existing: usd(1_000),
            asked: usd(2_000)
        }
    );

    fx.st.push(Script::FailNext {
        op: Op::OpenAllowance,
        fault: FAULT,
    });
    assert_eq!(
        fx.allowance(u.payer, &akey, usd(10)).await.must_err(),
        AllowanceError::Ledger(FAULT)
    );
    assert_eq!(
        fx.ledger.admission(Scope::Allowance(akey)).await,
        Err(ReadError::AllowanceNotOpen(akey)),
        "a fault before the open writes nothing"
    );
    fx.allowance(u.payer, &akey, usd(10))
        .await
        .must_with("the retry opens it");
}

async fn cap_arms(fx: &Fixture, ran: &Arc<AtomicUsize>) {
    let m = money(fx, DayCap::Unmetered, usd(1_000)).await;

    let k = fresh_key();
    let open = fx.engine.open_cap(m.aid, &k).await.must();
    assert_eq!(
        m.handle.with_work(&k, ran_closure(ran)).await.must_err(),
        CapError::KeyInUse
    );
    fx.engine.seal(open).await.must();
    assert_eq!(
        m.handle.with_work(&k, ran_closure(ran)).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Finished
        }
    );

    let swept = fresh_key();
    fx.engine.open_cap(m.aid, &swept).await.must();
    assert_eq!(fx.ledger.seal_swept(&swept).await, Ok(Applied::Now));
    assert_eq!(
        m.handle.with_work(&swept, ran_closure(ran)).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Swept
        }
    );

    // Racing opens of one key: one wins, every other is told KeyInUse as a value, never a fault.
    let contested = fresh_key();
    let racers: Vec<_> = (0..8)
        .map(|_| {
            let engine = fx.engine();
            let aid = m.aid;
            tokio::spawn(async move { engine.open_cap(aid, &contested).await })
        })
        .collect();
    let mut won = 0;
    for racer in racers {
        match within("a racing open_cap", racer).await.must() {
            Ok(_) => won += 1,
            Err(e) => assert_eq!(e, CapError::KeyInUse),
        }
    }
    assert_eq!(won, 1, "one live closure per key");

    let faulted = fresh_key();
    fx.st.push(Script::FailNext {
        op: Op::OpenCap,
        fault: FAULT,
    });
    assert_eq!(
        m.handle
            .with_work(&faulted, ran_closure(ran))
            .await
            .must_err(),
        CapError::Ledger(FAULT)
    );
    assert_eq!(seen(ran), 0);
    // Nothing was written: the same key is fresh, so this one RUNS.
    let again = count();
    let capped = m
        .handle
        .with_work(&faulted, ran_closure(&again))
        .await
        .must_with("a fault before the open leaves the key fresh");
    assert_eq!(seen(&again), 1);
    assert_eq!(
        capped.cap_spent,
        Spent::Sealed(Sum::Final {
            total: Usd::ZERO,
            listed: Usd::ZERO
        })
    );

    assert_eq!(counted(fx, Counted::Allowance(m.aid)).await, Usd::ZERO);
    assert_eq!(counted(fx, day_of(fx, m.payer)).await, Usd::ZERO);
    assert_eq!(
        fx.ledger
            .spend_at(Counted::Allowance(m.aid))
            .await
            .must()
            .parts()
            .reservations,
        0
    );
}

async fn nest_arms(fx: &Fixture, ran: &Arc<AtomicUsize>) {
    let u = fx.unit(usd(1_000), usd(1_000)).await;
    let root = fx.unit_spend(&u);

    assert_eq!(
        fx.spend()
            .with_cap(usd(10), ran_closure(ran))
            .await
            .must_err(),
        NestError::NotUnderCap
    );
    assert_eq!(
        root.with_cap(usd(1_001), ran_closure(ran)).await.must_err(),
        NestError::ExceedsParent {
            parent: usd(1_000),
            asked: usd(1_001)
        }
    );
    // Below a sub-cap the parent number is the sub-cap's own, not the allowance's.
    let r = ran.clone();
    let inner = root
        .with_cap(usd(900), move |s1| async move {
            s1.with_cap(usd(901), ran_closure(&r)).await.must_err()
        })
        .await
        .must()
        .value;
    assert_eq!(
        inner,
        NestError::ExceedsParent {
            parent: usd(900),
            asked: usd(901)
        }
    );

    // root is level 0; three levels below it is the most.
    let r = ran.clone();
    let deep = root
        .with_cap(usd(900), move |s1| async move {
            s1.with_cap(usd(800), move |s2| async move {
                s2.with_cap(usd(700), move |s3| async move {
                    s3.with_cap(usd(600), ran_closure(&r)).await.must_err()
                })
                .await
                .must()
                .value
            })
            .await
            .must()
            .value
        })
        .await
        .must()
        .value;
    assert_eq!(deep, NestError::TooDeep);

    fx.engine.seal(u.root).await.must();
    assert_eq!(
        root.with_cap(usd(10), ran_closure(ran)).await.must_err(),
        NestError::Sealed {
            reason: SealReason::Finished
        }
    );
    let (swept_key, swept) = fx.another_attempt(&u).await;
    assert_eq!(fx.ledger.seal_swept(&swept_key).await, Ok(Applied::Now));
    assert_eq!(
        fx.cap_spend(swept)
            .with_cap(usd(10), ran_closure(ran))
            .await
            .must_err(),
        NestError::Sealed {
            reason: SealReason::Swept
        }
    );

    let (_key, live) = fx.another_attempt(&u).await;
    fx.st.push(Script::FailNext {
        op: Op::OpenNested,
        fault: FAULT,
    });
    assert_eq!(
        fx.cap_spend(live)
            .with_cap(usd(10), ran_closure(ran))
            .await
            .must_err(),
        NestError::Ledger(FAULT)
    );
    assert_eq!(seen(ran), 0);
    let again = count();
    let sub = fx
        .cap_spend(live)
        .with_cap(usd(10), ran_closure(&again))
        .await
        .must_with("the sub-cap opens once the fault is gone");
    assert!(matches!(sub.cap_spent, Spent::Sealed(Sum::Final { .. })));
    assert_eq!(seen(&again), 1);

    assert_eq!(
        counted(fx, Counted::Allowance(u.allowance())).await,
        Usd::ZERO
    );
    assert_eq!(counted(fx, day_of(fx, u.payer)).await, Usd::ZERO);
}

// ---- C65 ----------------------------------------------------------------------------------------

pub(super) async fn c65(fx: &Fixture) {
    if fx.kind() == Kind::Fake {
        fake_cap_is_the_engine().await;
        let (p1, p2) = (
            Payer::from_test_uuid(Uuid::from_u128(1)),
            Payer::from_test_uuid(Uuid::from_u128(2)),
        );
        let fake = FakeLedger::open()
            .capped_payer(p1, DayCap::Unmetered)
            .capped_payer(p2, DayCap::Unmetered);
        // The concrete fake, through the same generic function the fixture's ledger runs below.
        same_answers(&fake, &fake, p1, p2, &fake.paying()).await;
        fake.flush().await;
    } else {
        println!("C65: fake_cap and fake.cap exist only on the fake; the generic part runs here");
    }
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let other = fx.capped_payer(DayCap::Unmetered).await;
    same_answers(&*fx.cap_ledger, &*fx.ledger, payer, other, &fx.spend()).await;
}

fn out_of_money<T: std::fmt::Debug>(r: Result<T, PayError<F>>) -> Exhausted {
    match r {
        Err(PayError::OutOfMoney(e)) => e,
        other => panic!("expected OutOfMoney, got {other:?}"),
    }
}

async fn pay_billed(spend: &Spend, hold_micro: i64, billed: i64) -> Result<Billed<R>, PayError<F>> {
    let n = count();
    spend
        .pay(
            price(hold_micro),
            ok_with(CallCost::stated(usd(billed)), &n),
        )
        .await
}

fn temp_ledger_spend(cap: Usd) -> Spend {
    // The ledger this Spend is built on is a temporary: it is gone when the block ends.
    let fake = FakeLedger::open();
    fake.cap(cap)
}

async fn fake_cap_is_the_engine() {
    // A hold equal to the cap is admitted; one micro-dollar more is refused by the allowance.
    let at = Spend::fake_cap(usd(100));
    pay_billed(&at, 100, 100)
        .await
        .must_with("equal is admitted");
    let e = out_of_money(pay_billed(&at, 1, 1).await);
    assert_eq!((e.limit, e.cap), (Limit::Allowance, usd(100)));
    let over = Spend::fake_cap(usd(100));
    let e = out_of_money(pay_billed(&over, 101, 101).await);
    assert_eq!(
        (e.limit, e.cap, e.asked),
        (Limit::Allowance, usd(100), usd(101))
    );

    // A Spend outlives the temporary ledger it was built from.
    let orphan = temp_ledger_spend(usd(100));
    pay_billed(&orphan, 60, 60)
        .await
        .must_with("the hub keeps the ledger alive");
    let e = out_of_money(pay_billed(&orphan, 41, 41).await);
    assert_eq!(e.limit, Limit::Allowance);

    // `fake.cap` keeps its ledger, so a charge can be read back.
    let fake = FakeLedger::open();
    let s = fake.cap(usd(100));
    let b = pay_billed(&s, 40, 25).await.must();
    assert_eq!(fake.charge_of(b.paid_ref).await, Charge::Stated(usd(25)));

    // Nested caps on the fake are the real nested caps.
    let (at_sub, over_sub) = s
        .with_cap(usd(10), |sub| async move {
            let at = pay_billed(&sub, 10, 10).await.is_ok();
            (at, out_of_money(pay_billed(&sub, 1, 1).await))
        })
        .await
        .must()
        .value;
    assert!(at_sub, "a hold equal to the sub-cap is admitted");
    assert_eq!(over_sub.limit, Limit::Meter);
    assert_eq!(
        s.with_cap(usd(101), |_sub| std::future::ready(()))
            .await
            .must_err(),
        NestError::ExceedsParent {
            parent: usd(100),
            asked: usd(101)
        }
    );
    let deep = s
        .with_cap(usd(90), |s1| async move {
            s1.with_cap(usd(80), |s2| async move {
                s2.with_cap(usd(70), |s3| async move {
                    s3.with_cap(usd(60), |_s4| std::future::ready(()))
                        .await
                        .must_err()
                })
                .await
                .must()
                .value
            })
            .await
            .must()
            .value
        })
        .await
        .must()
        .value;
    assert_eq!(deep, NestError::TooDeep);
    assert_eq!(
        fake.paying()
            .with_cap(usd(10), |_sub| std::future::ready(()))
            .await
            .must_err(),
        NestError::NotUnderCap
    );
    fake.flush().await;
    fake.assert_consistent();
}

/// Everything here goes through the traits both ledgers implement, so the fake and Postgres give
/// the same answers or one of them is not the engine (C09, C16, C59 without a lock).
async fn same_answers<L, Q>(ledger: &L, reads: &Q, payer: Payer, other: Payer, ambient: &Spend)
where
    L: CapLedger + ?Sized,
    Q: Reads + ?Sized,
{
    let akey = crate::fakes::test_allowance_key();
    let cap = usd(1_000);

    // C16: the opening is idempotent, and every refusal is a value.
    let first = ledger.allowance(payer, &akey, cap).await.must();
    let again = ledger
        .allowance(payer, &akey, cap)
        .await
        .must_with("same payer, same cap");
    assert_eq!(
        ledger.allowance(payer, &akey, usd(2_000)).await.must_err(),
        AllowanceError::NumbersChanged {
            existing: cap,
            asked: usd(2_000)
        }
    );
    assert_eq!(
        ledger.allowance(other, &akey, cap).await.must_err(),
        AllowanceError::OwnerMismatch { existing: payer }
    );
    let stranger = crate::fakes::test_payer();
    assert_eq!(
        ledger
            .allowance(stranger, &crate::fakes::test_allowance_key(), cap)
            .await
            .must_err(),
        AllowanceError::UnknownPayer(stranger)
    );

    // C09 / C59: key states, sub-caps and the seal, all inside one attempt.
    let key = fresh_key();
    let (inner, ambient_refusal) = {
        let (again, ambient) = (again.clone(), ambient.clone());
        let capped = first
            .with_work(&key, move |spend| async move {
                let in_use = again
                    .with_work(&key, |_s| std::future::ready(()))
                    .await
                    .must_err();
                let n = count();
                let own = spend
                    .pay(price(100), ok_with(CallCost::stated(usd(60)), &n))
                    .await;
                let above = spend
                    .with_cap(usd(1_001), |_s| std::future::ready(()))
                    .await
                    .must_err();
                let nested = spend
                    .with_cap(usd(200), |sub| async move {
                        let ok = pay_billed(&sub, 150, 150).await.is_ok();
                        (ok, out_of_money(pay_billed(&sub, 201, 201).await))
                    })
                    .await
                    .must()
                    .value;
                let not_under = ambient
                    .with_cap(usd(10), |_s| std::future::ready(()))
                    .await
                    .must_err();
                (in_use, own.is_ok(), above, nested, not_under)
            })
            .await
            .must();
        assert_eq!(
            capped.cap_spent,
            Spent::Sealed(Sum::Final {
                total: usd(210),
                listed: Usd::ZERO
            })
        );
        let (in_use, own_ok, above, (nested_ok, nested_over), not_under) = capped.value;
        assert_eq!(in_use, CapError::KeyInUse);
        assert!(own_ok && nested_ok);
        assert_eq!(nested_over.limit, Limit::Meter);
        (above, not_under)
    };
    assert_eq!(
        inner,
        NestError::ExceedsParent {
            parent: cap,
            asked: usd(1_001)
        }
    );
    assert_eq!(ambient_refusal, NestError::NotUnderCap);
    assert_eq!(
        reads.spend(Scope::Cap(key)).await.must().sum(),
        Sum::Final {
            total: usd(210),
            listed: Usd::ZERO
        },
        "the read says what the seal said"
    );
    assert_eq!(
        first
            .with_work(&key, |_s| std::future::ready(()))
            .await
            .must_err(),
        CapError::Sealed {
            reason: SealReason::Finished
        }
    );
    // A second attempt on the same allowance is a new key and sees the first one's spend.
    let second = first
        .with_work(&fresh_key(), |_s| std::future::ready(()))
        .await
        .must();
    assert!(matches!(second.cap_spent, Spent::Sealed(Sum::Final { total, .. }) if total == Usd::ZERO));
    assert_eq!(
        reads
            .admission(Scope::Allowance(akey))
            .await
            .must()
            .counted.at_most(),
        usd(210)
    );
    let drifts = reads.audit(Scope::Allowance(akey)).await.must();
    assert!(drifts.is_empty(), "{drifts:?}");
}

// ---- C66 ----------------------------------------------------------------------------------------

/// What the parked attempt hands out: its Spend and the call it has in flight.
type Parked = (Spend, tokio::task::JoinHandle<Result<PaidRef, PayError<F>>>);

/// An attempt that starts one gated call (60 billed of a 100 hold), hands its Spend out and parks
/// forever in the closure: the test decides how its future dies.
async fn parked_attempt(
    handle: Allowance,
    key: WorkKey,
    gate: Arc<Notify>,
    runs: Arc<AtomicUsize>,
    tx: oneshot::Sender<Parked>,
) -> Result<crate::cap::Capped<()>, CapError> {
    handle
        .with_work(&key, move |spend| async move {
            let call = tokio::spawn({
                let (spend, runs) = (spend.clone(), runs.clone());
                async move {
                    spend
                        .pay(price(100), gated(&gate, &runs, CallCost::stated(usd(60))))
                        .await
                        .map(|b| b.paid_ref)
                }
            });
            until("the call never started", || seen(&runs) == 1).await;
            sent_or_gone(tx.send((spend, call)));
            std::future::pending::<()>().await
        })
        .await
}

enum Death {
    /// The future raced against a token and lost: dropped by `select`.
    Select,
    /// The task running it aborted: dropped mid-poll.
    Abort,
}

pub(super) async fn c66(fx: &Fixture) {
    let m = money(fx, DayCap::Unmetered, usd(1_000)).await;
    for death in [Death::Select, Death::Abort] {
        cancelled_attempt(fx, &m, death).await;
    }
    ambient_still_takes_its_check(fx).await;
    no_drift(fx, Counted::Allowance(m.aid)).await;
}

fn seals(fx: &Fixture) -> usize {
    fx.st.calls().iter().filter(|c| c.op == Op::Seal).count()
}

async fn cancelled_attempt(fx: &Fixture, m: &Money, death: Death) {
    let key = fresh_key();
    let sealed_before = seals(fx);
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let (tx, rx) = oneshot::channel::<Parked>();
    let attempt = parked_attempt(m.handle.clone(), key, gate.clone(), runs.clone(), tx);
    let (spend, call) = match death {
        Death::Select => match select(Box::pin(attempt), rx).await {
            Either::Right((parked, attempt)) => {
                drop(attempt);
                parked.must()
            }
            Either::Left((ended, _)) => panic!("the parked attempt ended on its own: {ended:?}"),
        },
        Death::Abort => {
            let task = tokio::spawn(attempt);
            let parked = within("the attempt never parked", rx).await.must();
            task.abort();
            match task.await {
                Err(e) if e.is_cancelled() => {}
                other => panic!("expected the task to be aborted, got {other:?}"),
            }
            parked
        }
    };

    // The drop called nothing on the ledger: the guard only set a flag.
    let before = fx.st.calls().len();
    tokio::time::sleep(Duration::from_millis(8)).await;
    assert_eq!(fx.st.calls().len(), before, "the guard made a ledger call");
    assert_eq!(
        seals(fx),
        sealed_before,
        "a drop sealed: the guard only sets a flag"
    );

    // The key stays open: nobody sealed it.
    let ran = count();
    assert_eq!(
        m.handle.with_work(&key, ran_closure(&ran)).await.must_err(),
        CapError::KeyInUse
    );
    assert_eq!(seen(&ran), 0);

    // The Spend's next call is refused as cancelled: the hold is taken, then voided, and the
    // closure never runs.
    let n = count();
    let e = spend
        .pay(price(10), ok_with(CallCost::stated(usd(5)), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Stopped(Stopped::Cancelled)), "{e:?}");
    assert_eq!(seen(&n), 0);
    let rows = fx.ledger.spend(Scope::Cap(key)).await.must();
    assert_eq!(
        rows.parts().voided_calls,
        1,
        "a Voided row, nothing counted for it"
    );
    assert_eq!(
        rows.parts().held_calls,
        1,
        "the call in flight still holds its 100"
    );

    // The sweep seals it Swept, and only the sweep did: the first seal says Now.
    assert_eq!(fx.ledger.seal_swept(&key).await, Ok(Applied::Now));
    assert_eq!(fx.ledger.seal_swept(&key).await, Ok(Applied::Already));
    assert_eq!(
        m.handle.with_work(&key, ran_closure(&ran)).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Swept
        }
    );
    assert_eq!(seen(&ran), 0);
    // A sealed cap says so before it says cancelled: the reserve is where the seal is read.
    let e = spend
        .pay(price(10), ok_with(CallCost::stated(usd(5)), &n))
        .await
        .must_err();
    assert!(
        matches!(
            e,
            PayError::Stopped(Stopped::Sealed {
                reason: SealReason::Swept
            })
        ),
        "{e:?}"
    );
    assert_eq!(seen(&n), 0);

    // A new key on the same allowance opens at once, and runs.
    let n2 = count();
    let capped = m
        .handle
        .with_work(&fresh_key(), |spend| async move {
            spend
                .pay(price(10), ok_with(CallCost::stated(usd(5)), &n2))
                .await
                .is_ok()
        })
        .await
        .must();
    assert!(capped.value);

    // The call that was already in flight settles, past the seal and past the cancel.
    gate.notify_one();
    let paid = within("the in-flight call", call).await.must().must();
    assert_eq!(charge(fx, paid.id()).await, Charge::Stated(usd(60)));
    fx.flush().await;
}

async fn ambient_still_takes_its_check(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let spend = fx.ambient_spend(p, cancel_flag(&flag));
    let n = count();
    spend
        .pay(price(10), ok_with(CallCost::stated(usd(5)), &n))
        .await
        .must();
    assert_eq!(seen(&n), 1);
    flag.store(true, Ordering::SeqCst);
    let e = spend
        .pay(price(10), ok_with(CallCost::stated(usd(5)), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Stopped(Stopped::Cancelled)), "{e:?}");
    assert_eq!(seen(&n), 1, "a cancelled ambient call never dispatches");
    let rows = fx
        .ledger
        .spend(Scope::PayerDay {
            payer: p.into(),
            day: today(fx),
        })
        .await
        .must();
    assert_eq!(rows.parts().voided_calls, 1);
}

/// C77: a `with_work` future dropped while it waits for in-flight calls (after the closure returned,
/// before the seal answered) still cancels the Spends the app holds (review finding 14). The key
/// stays open, as for any dropped attempt.
pub(super) async fn c77(fx: &Fixture) {
    let m = money(fx, DayCap::Unmetered, usd(1_000)).await;
    let key = fresh_key();
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let (tx, rx) = oneshot::channel::<Spend>();
    let attempt = {
        let (handle, gate, runs) = (m.handle.clone(), gate.clone(), runs.clone());
        async move {
            handle
                .with_work(&key, move |spend| async move {
                    // a call still in flight when the closure returns: the seal waits for it
                    drop(tokio::spawn({
                        let (spend, gate, runs) = (spend.clone(), gate.clone(), runs.clone());
                        async move {
                            drop(
                                spend
                                    .pay(price(100), gated(&gate, &runs, CallCost::stated(usd(60))))
                                    .await,
                            );
                        }
                    }));
                    until("the call never started", || seen(&runs) == 1).await;
                    sent_or_gone(tx.send(spend));
                })
                .await
        }
    };
    let kept = match select(
        Box::pin(attempt),
        Box::pin(async {
            let spend = within("the closure never returned a spend", rx).await.must();
            // the closure has returned and the seal is now waiting on the gated call
            tokio::time::sleep(Duration::from_millis(10)).await;
            spend
        }),
    )
    .await
    {
        Either::Right((spend, attempt)) => {
            drop(attempt);
            spend
        }
        Either::Left((ended, _)) => panic!("the attempt ended before the drop: {ended:?}"),
    };
    let n = count();
    let e = kept
        .pay(price(10), ok_with(CallCost::stated(usd(5)), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Stopped(Stopped::Cancelled)), "{e:?}");
    assert_eq!(seen(&n), 0);
    gate.notify_waiters();
    gate.notify_one();
    fx.flush().await;
}
