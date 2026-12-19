//! C41, C47, C51: the outbox, `flush`, the failed-void path and the seal's re-submission. (C42, the
//! contract's own call sites, is in `callsite.rs`.)

use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Notify;

use crate::cap::Spent;
use crate::config::CancelCheck;
use crate::cost::CallCost;
use crate::engine::{PendingClose, Route};
use crate::errors::{CapError, LedgerFault, PayError, Stopped};
use crate::fakes::{FakeLedger, Op, Script};
use crate::ids::{DayCap, ReservationId, SealReason, WorkKey};
use crate::reads::{Abandon, Charge, Scope, Sweeps};
use crate::usd::Usd;

use super::fixture::{Fixture, Kind};
use super::kit::*;

const FAKE_FAULT: LedgerFault = LedgerFault::Unavailable;

async fn started(runs: &Arc<std::sync::atomic::AtomicUsize>) {
    within("the call never started", async {
        while seen(runs) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

fn gated(
    gate: &Arc<Notify>,
    runs: &Arc<std::sync::atomic::AtomicUsize>,
    cost: CallCost,
) -> impl FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<R, F>> + Send>>
       + Send
       + 'static {
    let (gate, runs) = (gate.clone(), runs.clone());
    move || {
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
            gate.notified().await;
            Ok(R(cost))
        })
    }
}

pub(super) async fn c41(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, CancelCheck::never());
    let n = count();
    // the outbox thread is named; the fake needs no runtime to be built
    if fx.kind() == Kind::Fake {
        assert_eq!(
            fx.hub.outbox_thread_name().as_deref(),
            Some("budget-outbox")
        );
        let built = std::thread::spawn(FakeLedger::open)
            .join()
            .must_with("FakeLedger::open needs no runtime");
        drop(built);
    }
    // the outbox re-submits every transient fault of a settle OR a void; a bug fault is not one
    // (it used to be retried forever, which contradicted budget-detail (21), so that case moved below)
    for fault in [
        LedgerFault::Unavailable,
        LedgerFault::Busy {
            sqlstate: crate::errors::Sqlstate::Code(*b"40001"),
        },
        LedgerFault::NotPermitted,
    ] {
        fx.st.push(Script::FailNext {
            op: Op::Settle,
            fault,
        });
    }
    let b = spend
        .pay(price(100), ok_with(CallCost::stated(usd(11)), &n))
        .await
        .must();
    fx.flush().await;
    assert_eq!(charge(fx, b.paid_ref.id()).await, Charge::Stated(usd(11)));
    fx.st.push(Script::FailNext {
        op: Op::Void,
        fault: LedgerFault::Busy {
            sqlstate: crate::errors::Sqlstate::Code(*b"55P03"),
        },
    });
    fx.st.push(Script::FailNext {
        op: Op::Void,
        fault: FAKE_FAULT,
    });
    let e = fx
        .ambient_spend(p, CancelCheck::from_fn(|| true))
        .pay(price(100), ok_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Stopped(Stopped::Cancelled)));
    fx.flush().await;
    assert_eq!(
        fx.ledger
            .spend(Scope::PayerDay {
                payer: p.into(),
                day: today(fx)
            })
            .await
            .must()
            .parts()
            .held_calls,
        0
    );

    // a bug fault ends a settle or a void: logged, never retried (neither queued to the outbox on
    // an inline bug, nor retried by the outbox when a queued retry meets one), and the row stays
    // Held (counted at its hold) for the app's sweep.
    let bug = || LedgerFault::Bug {
        sqlstate: crate::errors::Sqlstate::Code(*b"40P01"),
        table: None,
    };
    // 1. Inline bug fault on settle: stopped immediately without queuing to the outbox.
    fx.st.push(Script::FailNext {
        op: Op::Settle,
        fault: bug(),
    });
    let b = spend
        .pay(price(100), ok_with(CallCost::stated(usd(12)), &n))
        .await
        .must();
    fx.hub
        .flush(Duration::from_secs(10))
        .await
        .must_with("an inline bug-faulted settle ends, never retried");
    assert_eq!(fx.st.remaining_scripts(), 0);
    assert!(
        matches!(charge(fx, b.paid_ref.id()).await, Charge::Held(_)),
        "a settle that met an inline bug fault was retried until it closed"
    );
    // 2. Transient inline settle fault -> outbox meets a bug fault: outbox stops, never retries.
    fx.st.push(Script::FailNext {
        op: Op::Settle,
        fault: FAKE_FAULT,
    });
    fx.st.push(Script::FailNext {
        op: Op::Settle,
        fault: bug(),
    });
    let b2 = spend
        .pay(price(100), ok_with(CallCost::stated(usd(12)), &n))
        .await
        .must();
    fx.hub
        .flush(Duration::from_secs(10))
        .await
        .must_with("an outbox bug-faulted settle ends, never retried");
    assert_eq!(fx.st.remaining_scripts(), 0);
    assert!(
        matches!(charge(fx, b2.paid_ref.id()).await, Charge::Held(_)),
        "a settle that met an outbox bug fault was retried until it closed"
    );
    // 3. Inline bug fault on void: stopped immediately without queuing to the outbox.
    let void_p = fx.ambient_payer(DayCap::Unmetered).await;
    fx.st.push(Script::FailNext {
        op: Op::Void,
        fault: bug(),
    });
    let e = fx
        .ambient_spend(void_p, CancelCheck::from_fn(|| true))
        .pay(price(100), ok_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Stopped(Stopped::Cancelled)));
    fx.hub
        .flush(Duration::from_secs(10))
        .await
        .must_with("an inline bug-faulted void ends, never retried");
    assert_eq!(fx.st.remaining_scripts(), 0);
    // 4. Transient inline void fault -> outbox meets a bug fault: outbox stops, never retries.
    fx.st.push(Script::FailNext {
        op: Op::Void,
        fault: FAKE_FAULT,
    });
    fx.st.push(Script::FailNext {
        op: Op::Void,
        fault: bug(),
    });
    let e = fx
        .ambient_spend(void_p, CancelCheck::from_fn(|| true))
        .pay(price(100), ok_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Stopped(Stopped::Cancelled)));
    fx.hub
        .flush(Duration::from_secs(10))
        .await
        .must_with("an outbox bug-faulted void ends, never retried");
    assert_eq!(fx.st.remaining_scripts(), 0);
    assert_eq!(
        fx.ledger
            .spend(Scope::PayerDay {
                payer: void_p.into(),
                day: today(fx)
            })
            .await
            .must()
            .parts()
            .held_calls,
        2,
        "a void that met a bug fault was retried until it closed"
    );

    // a settle that answers Conflict or UnknownReservation is logged and NOT retried
    let r = admit(fx, &Route::Ambient(p), 100).await;
    settle(fx, &r, stated(40)).await.must();
    let conflicting = PendingClose::Settle {
        ticket: r.ticket.clone(),
        actual: stated(41),
    };
    assert!(fx.hub.submit_for_test(fx.engine(), conflicting).is_ok());
    let ghost = crate::engine::Ticket {
        paid_ref: crate::ids::PaidRef::new(new_key()),
    };
    assert!(fx
        .hub
        .submit_for_test(
            fx.engine(),
            PendingClose::Settle {
                ticket: ghost,
                actual: stated(1)
            }
        )
        .is_ok());
    fx.hub
        .flush(Duration::from_secs(10))
        .await
        .must_with("a Conflict or UnknownReservation item ends, never retried");
    assert_eq!(
        charge(fx, r.id).await,
        Charge::Stated(usd(40)),
        "the first stands"
    );

    // flush: Ok only when no call is in flight and the outbox is empty; else the true counts
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let call = tokio::spawn({
        let spend = spend.clone();
        let (gate, runs) = (gate.clone(), runs.clone());
        async move {
            spend
                .pay(price(100), gated(&gate, &runs, CallCost::stated(usd(5))))
                .await
                .map(|_| ())
        }
    });
    started(&runs).await;
    let pending = fx.hub.flush(Duration::from_millis(10)).await.must_err();
    assert_eq!(
        (pending.in_flight, pending.settles, pending.voids),
        (1, 0, 0)
    );
    gate.notify_one();
    call.await.must().must();
    fx.hub.flush(Duration::from_secs(10)).await.must();
    // a settle held in the outbox is counted: fail the first attempt, stall the retry
    fx.st.push(Script::FailNext {
        op: Op::Settle,
        fault: FAKE_FAULT,
    });
    fx.st.push(Script::StallBefore(Op::Settle));
    let b = spend
        .pay(price(100), ok_with(CallCost::stated(usd(6)), &n))
        .await
        .must();
    let pending = within("flush", fx.hub.flush(Duration::from_millis(8)))
        .await
        .must_err();
    assert_eq!((pending.settles, pending.voids), (1, 0), "{pending:?}");
    // a permanently stuck item keeps the thread alive and flush returns Err(Pending) at its deadline
    assert!(fx.hub.flush(Duration::from_millis(8)).await.is_err());
    release(fx, Op::Settle);
    fx.flush().await;
    assert_eq!(charge(fx, b.paid_ref.id()).await, Charge::Stated(usd(6)));
}

/// Releases a stalled op on whichever ledger the fixture wraps.
fn release(fx: &Fixture, op: Op) {
    fx.st.release_for_suite(op);
}

pub(super) async fn c47(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let n = count();
    // (a) a cancel with a void failing twice: Cancelled at once, the row ends Voided, never Unknown
    for _ in 0..2 {
        fx.st.push(Script::FailNext {
            op: Op::Void,
            fault: FAKE_FAULT,
        });
    }
    let e = fx
        .ambient_spend(p, CancelCheck::from_fn(|| true))
        .pay(price(100), ok_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Stopped(Stopped::Cancelled)));
    assert_eq!(seen(&n), 0);
    fx.flush().await;
    let b = fx
        .ledger
        .spend(Scope::PayerDay {
            payer: p.into(),
            day: today(fx),
        })
        .await
        .must()
        .parts();
    assert_eq!((b.voided_calls, b.held_calls, b.unknown_calls), (1, 0, 0));
    // (d) a re-submission after a void that committed: the second void is AlreadyClosed, no double release
    fx.st.push(Script::FailAfterCommit {
        op: Op::Void,
        fault: FAKE_FAULT,
    });
    let e = fx
        .ambient_spend(p, CancelCheck::from_fn(|| true))
        .pay(price(100), ok_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Stopped(Stopped::Cancelled)));
    fx.flush().await;
    assert_eq!(counted_day(fx, p).await.counted.at_most(), Usd::ZERO);
    // (e) flush is not Ok while a void is pending: fail the first void, stall the retry
    fx.st.push(Script::FailNext {
        op: Op::Void,
        fault: FAKE_FAULT,
    });
    fx.st.push(Script::StallBefore(Op::Void));
    let e = fx
        .ambient_spend(p, CancelCheck::from_fn(|| true))
        .pay(price(100), ok_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Stopped(Stopped::Cancelled)));
    let pending = within("flush", fx.hub.flush(Duration::from_millis(8)))
        .await
        .must_err();
    assert_eq!(pending.voids, 1, "{pending:?}");
    release(fx, Op::Void);
    fx.flush().await;
    assert_eq!(counted_day(fx, p).await.counted.at_most(), Usd::ZERO);
    // (b) the guard Drop: abort the task while its reply is slow (the row exists, nothing was
    // dispatched): the guard hands a Void to the outbox and the row is Voided after flush.
    let id = abort_in_notdispatched(fx, p).await;
    assert_eq!(charge(fx, id).await, Charge::Voided);
    let b = fx
        .ledger
        .spend(Scope::PayerDay {
            payer: p.into(),
            day: today(fx),
        })
        .await
        .must()
        .parts();
    assert_eq!(b.held_calls, 0);
}

/// A task whose reserve reply is slow is aborted by runtime shutdown: the row exists, no call was
/// dispatched, so the guard hands a void to the outbox.
async fn abort_in_notdispatched(fx: &Fixture, p: crate::ids::AmbientPayer) -> ReservationId {
    fx.st.push(Script::Delay {
        op: Op::Reserve,
        by: Duration::from_secs(3_600),
    });
    fx.warm_sockets().await;
    let spend = fx.ambient_spend(p, CancelCheck::never());
    let key = new_key();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .must();
        rt.block_on(async move {
            tokio::spawn(async move {
                // The runtime ends under this call: no outcome is ever read.
                crate::util::lose_reply(
                    spend
                        .pay_once(key, price(100), eff_with(CallCost::free(), &count()))
                        .await,
                );
            });
            tokio::time::sleep(Duration::from_millis(10)).await;
        });
        drop(rt);
        crate::util::sent_or_gone(done_tx.send(()));
    });
    match done_rx.await {
        Ok(()) | Err(_) => {}
    }
    fx.flush().await;
    key
}

pub(super) async fn c51(fx: &Fixture) {
    // (c) flush over in-flight: a gated call is counted until its close is answered
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, CancelCheck::never());
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let call = tokio::spawn({
        let spend = spend.clone();
        let (gate, runs) = (gate.clone(), runs.clone());
        async move {
            spend
                .pay(price(100), gated(&gate, &runs, CallCost::stated(usd(9))))
                .await
        }
    });
    started(&runs).await;
    let e = fx.hub.flush(Duration::from_millis(10)).await.must_err();
    assert_eq!(e.in_flight, 1);
    gate.notify_one();
    let b = call.await.must().must();
    fx.hub.flush(Duration::from_secs(10)).await.must();
    assert_eq!(charge(fx, b.paid_ref.id()).await, Charge::Stated(usd(9)));
    // a `pay` future dropped after its first poll is still counted until its close is answered
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let dropped = tokio::spawn({
        let spend = spend.clone();
        let (gate, runs) = (gate.clone(), runs.clone());
        async move {
            spend
                .pay(price(100), gated(&gate, &runs, CallCost::stated(usd(9))))
                .await
                .map(|_| ())
        }
    });
    started(&runs).await;
    dropped.abort();
    match dropped.await {
        Ok(_) | Err(_) => {}
    }
    assert_eq!(
        fx.hub
            .flush(Duration::from_millis(10))
            .await
            .must_err()
            .in_flight,
        1
    );
    gate.notify_one();
    fx.flush().await;
    // (e) in_flight never leaks across a refusal, a cancel and a panic
    let n = count();
    let cancelled = fx
        .ambient_spend(p, CancelCheck::from_fn(|| true))
        .pay(price(1), ok_with(CallCost::free(), &n))
        .await;
    assert!(matches!(
        cancelled,
        Err(PayError::Stopped(Stopped::Cancelled))
    ));
    let refused = fx
        .ambient_spend(
            fx.ambient_payer(DayCap::Limited(Usd::ZERO)).await,
            CancelCheck::never(),
        )
        .pay(price(1), ok_with(CallCost::free(), &n))
        .await;
    assert!(matches!(refused, Err(PayError::OutOfMoney(_))));
    let panicked = futures_util::FutureExt::catch_unwind(std::panic::AssertUnwindSafe(
        spend.pay(price(1), || async { Err::<R, F>(boom("boom")) }),
    ))
    .await;
    assert!(panicked.is_err(), "the panic resumes in the caller");
    fx.hub
        .flush(Duration::from_secs(10))
        .await
        .must_with("in_flight returned to zero");
    seal_is_resubmitted(fx).await;
    seal_bug_is_not_retried(fx).await;
    if fx.kind() == Kind::Fake {
        fake_outbox_lifetime().await;
    }
}

/// Panics with `msg`; typed as an `F` so a closure can return it without an unreachable tail.
fn boom(msg: &str) -> F {
    panic!("{msg}")
}

/// (h) the outbox carries seals too: an attempt whose seal met a fault returns `Spent::Unread`
/// at once, the outbox re-submits the seal, `flush` waits for it, and the key ends `Finished`
/// (a second `with_work` on it is `Sealed`, not `KeyInUse`).
async fn seal_is_resubmitted(fx: &Fixture) {
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let akey = crate::fakes::test_allowance_key();
    let allowance = fx.allowance(payer, &akey, usd(1_000_000)).await.must();
    let key = WorkKey::from(uuid::Uuid::new_v4());
    // The inline seal fails; the outbox's re-submission is held, so `flush` has a seal to wait for.
    fx.st.push(Script::FailNext {
        op: Op::Seal,
        fault: FAKE_FAULT,
    });
    fx.st.push(Script::StallBefore(Op::Seal));
    let n = count();
    let report = allowance
        .with_work(&key, async |spend| {
            spend
                .pay(price(100), ok_with(CallCost::stated(usd(7)), &n))
                .await
                .map(|b| b.paid_ref)
        })
        .await
        .must();
    assert!(
        matches!(report.cap_spent, Spent::Unread { ref fault } if *fault == FAKE_FAULT),
        "{:?}",
        report.cap_spent
    );
    let paid = report.value.must();
    let pending = within("flush", fx.hub.flush(Duration::from_millis(8)))
        .await
        .must_err();
    assert_eq!(pending.seals, 1, "{pending:?}");
    assert_eq!(
        allowance.with_work(&key, async |_spend| {}).await.must_err(),
        CapError::KeyInUse,
        "the seal has not landed yet"
    );
    release(fx, Op::Seal);
    fx.flush().await;
    assert_eq!(
        allowance.with_work(&key, async |_spend| {}).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Finished
        },
        "the re-submitted seal ended the key"
    );
    assert_eq!(charge(fx, paid.id()).await, Charge::Stated(usd(7)));
    let sum = fx.ledger.spend(Scope::Cap(key)).await.must().sum();
    assert_eq!(sum.bounds_usd(), (usd(7), usd(7)), "{sum:?}");
}

/// A seal that meets a bug fault is logged and NOT retried (budget-detail (21)); the meter stays
/// open, so the key reads `KeyInUse` until the app's sweep seals it. Verifies both:
/// (1) inline bug fault -> stopped immediately without queuing to the outbox;
/// (2) transient inline fault -> queued to outbox -> outbox meets a bug fault -> outbox stops.
async fn seal_bug_is_not_retried(fx: &Fixture) {
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let akey = crate::fakes::test_allowance_key();
    let allowance = fx.allowance(payer, &akey, usd(1_000_000)).await.must();
    let bug = || LedgerFault::Bug {
        sqlstate: crate::errors::Sqlstate::Code(*b"40P01"),
        table: None,
    };

    // (1) Inline bug fault: never queued to outbox, never retried.
    let key_inline = WorkKey::from(uuid::Uuid::new_v4());
    fx.st.push(Script::FailNext {
        op: Op::Seal,
        fault: bug(),
    });
    let n = count();
    let report = allowance
        .with_work(&key_inline, async |spend| {
            spend
                .pay(price(100), ok_with(CallCost::stated(usd(7)), &n))
                .await
                .map(|b| b.paid_ref)
        })
        .await
        .must();
    assert!(
        matches!(report.cap_spent, Spent::Unread { fault: LedgerFault::Bug { .. } }),
        "{:?}",
        report.cap_spent
    );
    assert_eq!(
        fx.hub.pending().seals,
        0,
        "an inline bug-faulted seal must not be queued to the outbox"
    );
    fx.hub
        .flush(Duration::from_secs(10))
        .await
        .must_with("an inline bug-faulted seal ends, never retried");
    assert_eq!(fx.st.remaining_scripts(), 0);
    assert_eq!(
        allowance.with_work(&key_inline, async |_spend| {}).await.must_err(),
        CapError::KeyInUse,
        "a seal that met an inline bug fault was retried until it landed"
    );

    // (2) Transient inline fault -> outbox meets a bug fault: outbox stops, never retries.
    let key_outbox = WorkKey::from(uuid::Uuid::new_v4());
    fx.st.push(Script::FailNext {
        op: Op::Seal,
        fault: FAKE_FAULT,
    });
    fx.st.push(Script::FailNext {
        op: Op::Seal,
        fault: bug(),
    });
    let report2 = allowance
        .with_work(&key_outbox, async |spend| {
            spend
                .pay(price(100), ok_with(CallCost::stated(usd(7)), &n))
                .await
                .map(|b| b.paid_ref)
        })
        .await
        .must();
    assert!(
        matches!(report2.cap_spent, Spent::Unread { ref fault } if *fault == FAKE_FAULT),
        "{:?}",
        report2.cap_spent
    );
    fx.hub
        .flush(Duration::from_secs(10))
        .await
        .must_with("an outbox bug-faulted seal ends, never retried");
    assert_eq!(fx.st.remaining_scripts(), 0);
    assert_eq!(
        allowance.with_work(&key_outbox, async |_spend| {}).await.must_err(),
        CapError::KeyInUse,
        "a seal that met an outbox bug fault was retried until it landed"
    );
}

/// C51 (a), (b), (d), (f), (g) on a ledger the check builds itself, so it can drop the handle.
async fn fake_outbox_lifetime() {
    // (a) drop the ledger handle, keep a Spend: a scripted settle fault still ends Stated
    let fake = FakeLedger::open();
    let spend = fake.paying();
    let st = fake.scripted.st.clone();
    let core = fake.core.clone();
    let weak_hub = Arc::downgrade(&fake.hub);
    drop(fake);
    for _ in 0..2 {
        st.push(Script::FailNext {
            op: Op::Settle,
            fault: FAKE_FAULT,
        });
    }
    let n = count();
    let b = spend
        .pay(price(100), ok_with(CallCost::stated(usd(21)), &n))
        .await
        .must();
    wait_row(&core, b.paid_ref.id(), Charge::Stated(usd(21))).await;
    // (d) drop every Spend: the outbox drains and the hub (and with it the sender) goes away
    st.push(Script::FailNext {
        op: Op::Settle,
        fault: FAKE_FAULT,
    });
    let b2 = spend
        .pay(price(100), ok_with(CallCost::stated(usd(22)), &n))
        .await
        .must();
    drop(spend);
    wait_row(&core, b2.paid_ref.id(), Charge::Stated(usd(22))).await;
    within("the hub to be released", async {
        while weak_hub.upgrade().is_some() {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;

    // (f) CROSS-RUNTIME: built on a plain thread (no runtime), used on a second runtime that is
    // dropped right after the call returns: the row still ends Stated.
    let fake = std::thread::spawn(FakeLedger::open).join().must();
    let spend = fake.paying();
    fake.script(Script::FailNext {
        op: Op::Settle,
        fault: FAKE_FAULT,
    });
    fake.script(Script::FailNext {
        op: Op::Settle,
        fault: FAKE_FAULT,
    });
    let n2 = count();
    let id = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .must();
        let b = rt
            .block_on(spend.pay(price(100), ok_with(CallCost::stated(usd(23)), &n2)))
            .must();
        drop(rt);
        b.paid_ref
    })
    .join()
    .must();
    assert_eq!(fake.charge_of(id).await, Charge::Stated(usd(23)));

    // (g) a closed sink: kill the outbox thread, then run a pay whose settle faults twice: the
    // task's inline re-submit ends the row Stated.
    let fake = FakeLedger::open();
    fake.kill_outbox();
    assert!(fake.hub.outbox_gone());
    fake.script(Script::FailNext {
        op: Op::Settle,
        fault: FAKE_FAULT,
    });
    fake.script(Script::FailNext {
        op: Op::Settle,
        fault: FAKE_FAULT,
    });
    let b = fake
        .paying()
        .pay(price(100), ok_with(CallCost::stated(usd(24)), &count()))
        .await
        .must();
    fake.flush().await;
    assert_eq!(fake.charge_of(b.paid_ref).await, Charge::Stated(usd(24)));
    // ... and a task aborted after the outbox died leaves the row open for the sweep, which closes it Unknown
    fake.script(Script::Delay {
        op: Op::Reserve,
        by: Duration::from_secs(3_600),
    });
    let spend = fake.paying();
    let key = new_key();
    let (tx, rx) = tokio::sync::oneshot::channel();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .must();
        rt.block_on(async move {
            tokio::spawn(async move {
                // The runtime ends under this call: no outcome is ever read.
                crate::util::lose_reply(
                    spend
                        .pay_once(key, price(100), eff_with(CallCost::free(), &count()))
                        .await,
                );
            });
            tokio::time::sleep(Duration::from_millis(10)).await;
        });
        drop(rt);
        crate::util::sent_or_gone(tx.send(()));
    });
    match rx.await {
        Ok(()) | Err(_) => {}
    }
    assert!(
        fake.open_holds().contains(&key),
        "with the outbox gone the row stays open"
    );
    // `flush` is honest that this close can never run in-process: the sweep takes it over
    assert!(fake.pending().in_flight == 0 && fake.pending().settles + fake.pending().voids >= 1);
    fake.clock().advance(Duration::from_secs(7_200));
    fake.close_abandoned(
        Abandon::Ambient,
        Duration::from_secs(3_600),
        nz(10),
    )
    .await
    .must();
    fake.forgive_orphans();
    assert!(matches!(
        fake.charge_of(crate::ids::PaidRef::new(key)).await,
        Charge::Unknown { .. }
    ));
    fake.crash();
    fake.assert_consistent();
}

async fn wait_row(core: &Arc<crate::fakes::FakeCore>, id: ReservationId, want: Charge) {
    within("the row to settle", async {
        loop {
            let costs = crate::util::lock(&core.state).cost_of(&[id]).must();
            if costs.first().copied() == Some(Some(want)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
}

/// C80: a task that ends without ever answering (runtime shutdown aborts it under a caller that is
/// still alive) is `Stopped::TaskLost { id }`: not `LedgerDown`, because the ledger did nothing wrong
/// and said nothing, and not a bug the caller can act on. The row is still closed by the dead task's
/// guard through the outbox, Unknown (the call may have gone out).
pub(super) async fn c80(fx: &Fixture) {
    use std::future::Future;
    use std::pin::Pin;
    use std::task::Poll;

    type Paid = Pin<Box<dyn Future<Output = Result<crate::cost::Billed<R>, PayError<F>>> + Send>>;
    fx.warm_sockets().await;
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, CancelCheck::never());
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let (tx, rx) = tokio::sync::oneshot::channel::<Paid>();
    std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .must();
        let (task_gate, task_runs) = (gate.clone(), runs.clone());
        let mut caller: Paid = Box::pin(async move {
            spend
                .pay(price(100), gated(&task_gate, &task_runs, CallCost::stated(usd(9))))
                .await
        });
        rt.block_on(async {
            // One poll inside THIS runtime: the pay's task is spawned onto it, and runs to its gate.
            std::future::poll_fn(|cx| {
                match caller.as_mut().poll(cx) {
                    Poll::Ready(_) | Poll::Pending => Poll::Ready(()),
                }
            })
            .await;
            started(&runs).await;
        });
        // Shutdown aborts the task at its gate; the caller (moved out, alive) is left waiting on it.
        drop(rt);
        crate::util::sent_or_gone(tx.send(caller));
    });
    let caller = rx.await.must();
    let e = caller.await.must_err();
    let PayError::Stopped(stopped) = e else {
        panic!("a dead task is Stopped, got {e:?}")
    };
    let Stopped::TaskLost { id } = stopped else {
        panic!("a dead task is TaskLost, not a ledger fault: {stopped:?}")
    };
    assert!(!stopped.is_bug());
    // the guard's Drop handed the stored close to the outbox: the call may have gone out, so Unknown
    let id = ReservationId::from_uuid(id).must();
    fx.flush().await;
    assert!(matches!(charge(fx, id).await, Charge::Unknown { .. }));
}
