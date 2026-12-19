//! C21, C44, C45, C46: the spawned paid call: drop, cancel, fault, panic, admission before dispatch.

use std::panic::AssertUnwindSafe;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use futures_util::FutureExt;
use tokio::sync::Notify;
use tracing::Instrument;

use crate::config::CancelCheck;
use crate::cost::{CallCost, FailCost, Metered, Once, Prior};
use crate::engine::{Engine, Reserve, Route};
use crate::errors::{LedgerFault, Misuse, PayError, Stopped};
use crate::fakes::{Op, Script};
use crate::ids::{DayCap, ReservationId};
use crate::reads::{Charge, Counted, Scope};
use crate::usd::Usd;

use super::fixture::{Fixture, Kind};
use super::kit::*;
use super::spans::SpanLog;

/// A closure whose call parks on `gate` and counts how many times it ran.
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

/// Waits for an aborted task to be gone; its result is the abort itself, never a value.
async fn aborted(task: tokio::task::JoinHandle<Result<(), PayError<F>>>) {
    match task.await {
        Ok(_) | Err(_) => {}
    }
}

/// Panics with `msg`; typed as an `F` so a closure can return it without an unreachable tail.
fn boom(msg: &str) -> F {
    panic!("{msg}")
}

async fn until(what: &str, f: impl Fn() -> bool) {
    within(what, async {
        while !f() {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

async fn ledger_down(r: Result<crate::cost::Billed<R>, PayError<F>>) -> uuid::Uuid {
    match r {
        Err(PayError::Stopped(Stopped::LedgerDown { id, .. })) => id,
        other => panic!("expected LedgerDown, got {other:?}"),
    }
}

pub(super) async fn c21(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, CancelCheck::never());

    // (a) the caller dropped mid-call: no open row and no unnamed Stated; the row is Unclaimed,
    // and a dropped free() is Unclaimed(0).
    for cost in [CallCost::stated(usd(70)), CallCost::free()] {
        let (gate, runs) = (Arc::new(Notify::new()), count());
        let caller = tokio::spawn({
            let spend = spend.clone();
            let (gate, runs) = (gate.clone(), runs.clone());
            async move {
                spend
                    .pay(price(100), gated(&gate, &runs, cost))
                    .await
                    .map(|_| ())
            }
        });
        until("the call never started", || seen(&runs) == 1).await;
        caller.abort();
        aborted(caller).await;
        gate.notify_one();
        fx.flush().await;
        let rows = fx
            .ledger
            .spend(Scope::PayerDay {
                payer: p.into(),
                day: today(fx),
            })
            .await
            .must();
        assert_eq!(
            rows.parts().held_calls,
            0,
            "no open row after the caller was dropped"
        );
        let last = rows.parts().reservations;
        assert!(last >= 1);
        let adm = fx
            .ledger
            .admission(Scope::PayerDay {
                payer: p.into(),
                day: today(fx),
            })
            .await
            .must();
        assert_eq!(adm.unconfirmed, Usd::ZERO);
    }
    let b = fx
        .ledger
        .spend(Scope::PayerDay {
            payer: p.into(),
            day: today(fx),
        })
        .await
        .must()
        .parts();
    assert_eq!(
        (b.unclaimed_calls, b.unclaimed, b.free_calls),
        (1, usd(70), 1),
        "{b:?}"
    );

    // (b) a cancel check that fires: Stopped::Cancelled, a Voided row, closure never invoked.
    for cancel in [
        cancel_flag(&Arc::new(std::sync::atomic::AtomicBool::new(true))),
        CancelCheck::from_fn(|| true),
    ] {
        let n = count();
        let e = fx
            .ambient_spend(p, cancel)
            .pay(price(100), ok_with(CallCost::free(), &n))
            .await
            .must_err();
        assert!(matches!(e, PayError::Stopped(Stopped::Cancelled)), "{e:?}");
        assert!(e.paid_ref().is_none());
        assert_eq!(seen(&n), 0);
    }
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
    assert_eq!(b.voided_calls, 2);
    // a flag set DURING the call changes nothing
    let flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let during = tokio::spawn({
        let spend = fx.ambient_spend(p, cancel_flag(&flag));
        let (gate, runs) = (gate.clone(), runs.clone());
        async move {
            spend
                .pay(price(100), gated(&gate, &runs, CallCost::stated(usd(5))))
                .await
        }
    });
    until("the call never started", || seen(&runs) == 1).await;
    flag.store(true, Ordering::SeqCst);
    gate.notify_one();
    let ok = during.await.must().must();
    assert_eq!(charge(fx, ok.paid_ref.id()).await, Charge::Stated(usd(5)));

    // (c) Err(e): unknown settles Unknown with the error carrying paid_ref; free() settles Stated(0).
    let n = count();
    let e = spend
        .pay_once(new_key(), price(100), err_with(FailCost::unknown(), &n))
        .await
        .must_err();
    let PayError::Call { paid_ref, .. } = e else {
        panic!()
    };
    assert_eq!(
        charge(fx, paid_ref.id()).await,
        Charge::Unknown { bound: hold(100) }
    );
    let e = spend
        .pay_once(new_key(), price(100), err_with(free_err(), &n))
        .await
        .must_err();
    let PayError::Call { paid_ref, .. } = e else {
        panic!()
    };
    assert_eq!(charge(fx, paid_ref.id()).await, Charge::Stated(Usd::ZERO));
    // a timeout INSIDE call comes back as Call{error, paid_ref}
    let e = spend
        .pay(price(100), || async {
            let r = tokio::time::timeout(
                Duration::from_millis(5),
                std::future::pending::<Result<R, F>>(),
            )
            .await;
            match r {
                Ok(v) => v,
                Err(_elapsed) => Err(F(FailCost::unknown())),
            }
        })
        .await
        .must_err();
    assert!(matches!(e, PayError::Call { .. }));

    // (e) the caller's span is an ancestor of every budget span. `tracing` caches, per callsite,
    // whether any subscriber wants it; a parallel test thread that hit the callsite first (with no
    // subscriber) can leave it cached as "never" until the interest cache is rebuilt, so a miss
    // is retried after a rebuild. A span that is never recorded, or has no caller ancestor, still
    // fails the check after the retries.
    let mut linked = false;
    for _ in 0..50 {
        let log = SpanLog::default();
        let guard = log.install();
        let caller = tracing::info_span!("caller");
        let n = count();
        spend
            .pay(price(100), ok_with(CallCost::free(), &n))
            .instrument(caller.clone())
            .await
            .must();
        fx.flush().await;
        drop(guard);
        let pay_linked = log.has_descendant("caller", "budget.pay");
        let reserve_linked =
            fx.kind() != Kind::Pg || log.has_descendant("caller", "budget.reserve");
        if pay_linked && reserve_linked {
            linked = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        linked,
        "the caller's span must be an ancestor of budget.pay (and budget.reserve on Postgres)"
    );

    // (g) a settle scripted to fail three different ways: the outbox re-submits, the row ends Stated
    for fault in [
        LedgerFault::Unavailable,
        LedgerFault::Busy {
            sqlstate: crate::errors::Sqlstate::Code(*b"57014"),
        },
        LedgerFault::Busy {
            sqlstate: crate::errors::Sqlstate::Code(*b"55P03"),
        },
    ] {
        fx.st.push(Script::FailNext {
            op: Op::Settle,
            fault,
        });
    }
    let b = spend
        .pay(price(100), ok_with(CallCost::stated(usd(33)), &n))
        .await
        .must();
    fx.flush().await;
    assert_eq!(
        charge(fx, b.paid_ref.id()).await,
        Charge::Stated(usd(33)),
        "a known cost is never downgraded to Unknown"
    );

    // (h) FailAfterCommit on reserve: the hold ends Voided via void; LedgerDown{id} names it
    fx.st.push(Script::FailAfterCommit {
        op: Op::Reserve,
        fault: LedgerFault::Unavailable,
    });
    let n = count();
    let id = ledger_down(spend.pay(price(100), ok_with(CallCost::free(), &n)).await).await;
    fx.flush().await;
    assert_eq!(seen(&n), 0, "call not invoked");
    assert_eq!(
        charge(fx, ReservationId::from_uuid(id).must()).await,
        Charge::Voided
    );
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

    // (i) FailNext on reserve with nothing committed: the void is a tombstone, and a later reserve
    // of that id replays Voided.
    fx.st.push(Script::FailNext {
        op: Op::Reserve,
        fault: LedgerFault::Unavailable,
    });
    let id = ReservationId::from_uuid(
        ledger_down(spend.pay(price(100), ok_with(CallCost::free(), &n)).await).await,
    )
    .must();
    fx.flush().await;
    let (_a, got) = reserve_raw(fx, &Route::Ambient(p), id, hold(100)).await;
    assert!(
        matches!(got, Ok(Reserve::Replayed(ref r)) if r.charge == Charge::Voided),
        "{got:?}"
    );

    // (j) pay_once with FailAfterCommit on reserve: LedgerDown{id == key}, closure count 0, exactly
    // one Void guarded by this call's attempt, the row ends Voided; a second pay_once reads Voided.
    let key = new_key();
    let before = fx.st.calls().iter().filter(|c| c.op == Op::Void).count();
    fx.st.push(Script::FailAfterCommit {
        op: Op::Reserve,
        fault: LedgerFault::Unavailable,
    });
    let n = count();
    let e = spend
        .pay_once(key, price(100), eff_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(
        matches!(&e, PayError::Stopped(Stopped::LedgerDown { id, .. }) if *id == key.uuid()),
        "{e:?}"
    );
    fx.flush().await;
    assert_eq!(seen(&n), 0);
    let calls = fx.st.calls();
    let voids: Vec<_> = calls
        .iter()
        .filter(|c| c.op == Op::Void)
        .skip(before)
        .collect();
    let reserve_attempt = calls
        .iter()
        .rev()
        .find(|c| c.op == Op::Reserve && c.id == Some(key))
        .must()
        .attempt;
    let [only_void] = voids.as_slice() else {
        panic!("exactly one void, got {voids:?}")
    };
    assert_eq!(
        only_void.attempt, reserve_attempt,
        "the void is guarded by this call's attempt"
    );
    assert_eq!(charge(fx, key).await, Charge::Voided);
    match spend
        .pay_once(key, price(100), eff_with(CallCost::free(), &n))
        .await
        .must()
    {
        Once::Skipped(u) => assert_eq!(
            u.prior,
            Prior::Voided {
                retry_under: key.successor()
            }
        ),
        Once::Sent(_) => panic!("must not dispatch"),
    }
    // FailNext on reserve with nothing committed: the void is Tombstoned, a later reserve replays Voided.
    let key = new_key();
    fx.st.push(Script::FailNext {
        op: Op::Reserve,
        fault: LedgerFault::Unavailable,
    });
    let e = spend
        .pay_once(key, price(100), eff_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Stopped(Stopped::LedgerDown { .. })));
    fx.flush().await;
    assert_eq!(charge(fx, key).await, Charge::Voided);

    // (j2) the same with FailNext{Void, Unavailable} twice: pay_once returns LedgerDown at once, the
    // outbox re-submits, the row ends Voided, never Unknown, never left counted.
    let key = new_key();
    fx.st.push(Script::FailAfterCommit {
        op: Op::Reserve,
        fault: LedgerFault::Unavailable,
    });
    for _ in 0..2 {
        fx.st.push(Script::FailNext {
            op: Op::Void,
            fault: LedgerFault::Unavailable,
        });
    }
    let e = spend
        .pay_once(key, price(100), eff_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(matches!(e, PayError::Stopped(Stopped::LedgerDown { .. })));
    fx.flush().await;
    assert_eq!(charge(fx, key).await, Charge::Voided);
    // (k) for a plain pay
    fx.st.push(Script::FailAfterCommit {
        op: Op::Reserve,
        fault: LedgerFault::Unavailable,
    });
    for _ in 0..2 {
        fx.st.push(Script::FailNext {
            op: Op::Void,
            fault: LedgerFault::Unavailable,
        });
    }
    let id = ReservationId::from_uuid(
        ledger_down(spend.pay(price(100), ok_with(CallCost::free(), &n)).await).await,
    )
    .must();
    fx.flush().await;
    assert_eq!(charge(fx, id).await, Charge::Voided);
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

    // (l) a pay future dropped before its first poll reserves nothing; dropped after, the reserve,
    // call and settle still happen.
    let rows_before = fx
        .ledger
        .spend(Scope::PayerDay {
            payer: p.into(),
            day: today(fx),
        })
        .await
        .must()
        .parts().reservations;
    let n = count();
    drop(spend.pay(price(100), ok_with(CallCost::free(), &n)));
    fx.flush().await;
    assert_eq!(seen(&n), 0);
    assert_eq!(
        fx.ledger
            .spend(Scope::PayerDay {
                payer: p.into(),
                day: today(fx)
            })
            .await
            .must()
            .parts().reservations,
        rows_before
    );
}

pub(super) async fn c44(fx: &Fixture) {
    let unit = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let spend = fx.unit_spend(&unit);
    // pay dropped mid-call: the call still completes and settles. Dropped once the closure has
    // started, not after a fixed wait: a timer shorter than a reserve (Postgres under load) drops the
    // caller before the call is dispatched, and the dispatch count read next is still 0.
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let pay = Box::pin(spend.pay(
        price(1_000),
        gated(&gate, &runs, CallCost::stated(usd(400))),
    ));
    let started = Box::pin(until("the call started", || seen(&runs) == 1));
    match futures_util::future::select(pay, started).await {
        futures_util::future::Either::Left((r, _)) => {
            panic!("pay returned while its call is gated: {:?}", r.is_ok())
        }
        futures_util::future::Either::Right(((), pay)) => drop(pay),
    }
    assert_eq!(seen(&runs), 1);
    gate.notify_one();
    fx.flush().await;
    let b = fx
        .ledger
        .spend_at(Counted::Meter(unit.meter()))
        .await
        .must();
    assert_eq!(b.parts().held_calls, 0, "open_after = 0");
    assert_eq!(
        (b.parts().unclaimed, b.parts().unclaimed_calls),
        (usd(400), 1)
    );
    // a hedge: two pays raced against EACH OTHER leave the loser billed and Unclaimed, its cost in
    // the meter's spend, unattributed.
    let (g1, g2, runs) = (Arc::new(Notify::new()), Arc::new(Notify::new()), count());
    let (sa, sb) = (spend.clone(), spend.clone());
    let (ga, gb, ra, rb) = (g1.clone(), g2.clone(), runs.clone(), runs.clone());
    let a = Box::pin(async move {
        sa.pay(price(1_000), gated(&ga, &ra, CallCost::stated(usd(100))))
            .await
    });
    let b = Box::pin(async move {
        sb.pay(price(1_000), gated(&gb, &rb, CallCost::stated(usd(200))))
            .await
    });
    let race = tokio::spawn(async move {
        futures_util::future::select(a, b)
            .await
            .factor_first()
            .0
            .map(|b| b.paid_ref)
    });
    until("both hedges started", || seen(&runs) == 2).await;
    g1.notify_one();
    let winner = race.await.must().must();
    g2.notify_one();
    fx.flush().await;
    assert_eq!(charge(fx, winner.id()).await, Charge::Stated(usd(100)));
    let b = fx
        .ledger
        .spend_at(Counted::Meter(unit.meter()))
        .await
        .must()
        .parts();
    assert_eq!(
        b.unclaimed,
        usd(400 + 200),
        "the loser's cost is on the meter"
    );
    assert_eq!(b.held_calls, 0);
}

async fn caught<T>(f: impl std::future::Future<Output = T>) -> Result<T, String> {
    AssertUnwindSafe(f).catch_unwind().await.map_err(|p| {
        p.downcast_ref::<&str>()
            .map(|s| (*s).to_owned())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<a panic with a non-text payload>".to_owned())
    })
}

struct Bomb;
impl Metered for Bomb {
    type Kind = crate::cost::Repeatable;
    fn cost(&self) -> CallCost {
        panic!("boom in cost()")
    }
}

pub(super) async fn c45(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let spend = fx.ambient_spend(p, CancelCheck::never());
    let day = |fx: &Fixture| Scope::PayerDay {
        payer: p.into(),
        day: today(fx),
    };
    let parts = |fx: &Fixture| {
        let l = fx.ledger.clone();
        let d = Scope::PayerDay {
            payer: p.into(),
            day: today(fx),
        };
        async move { l.spend(d).await.must().parts() }
    };
    // in the future
    let r = caught(spend.pay(price(100), || async {
        Err::<R, F>(boom("boom in the future"))
    }))
    .await;
    assert_eq!(
        r.must_err(),
        "boom in the future",
        "the panic resumes in the caller"
    );
    // in the closure's synchronous prefix, after dispatch
    let r = caught(
        spend.pay(price(100), || -> std::future::Ready<Result<R, F>> {
            panic!("boom in the prefix")
        }),
    )
    .await;
    assert_eq!(r.must_err(), "boom in the prefix");
    // in cost(): inside the adapter poll, the slot stays Unknown{Lost}
    let r = caught(spend.pay(price(100), || async { Ok::<Bomb, F>(Bomb) })).await;
    assert_eq!(r.must_err(), "boom in cost()");
    fx.flush().await;
    let b = parts(fx).await;
    assert_eq!(
        (b.unknown_calls, b.unknown_bound, b.held_calls),
        (3, usd(300), 0),
        "{b:?}"
    );
    // in a CancelCheck, still before dispatch: the hold is voided and the panic resumes
    let n = count();
    let bad = fx.ambient_spend(
        p,
        CancelCheck::from_fn(|| panic!("boom in the cancel check")),
    );
    let r = caught(bad.pay(price(100), ok_with(CallCost::free(), &n))).await;
    assert_eq!(r.must_err(), "boom in the cancel check");
    assert_eq!(seen(&n), 0);
    fx.flush().await;
    let b = parts(fx).await;
    assert_eq!((b.voided_calls, b.held_calls), (1, 0));
    // the caller dropped first: logged, the row is Unknown
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let caller = tokio::spawn({
        let spend = spend.clone();
        let (gate, runs) = (gate.clone(), runs.clone());
        async move {
            spend
                .pay(price(100), move || {
                    let (gate, runs) = (gate.clone(), runs.clone());
                    async move {
                        runs.fetch_add(1, Ordering::SeqCst);
                        gate.notified().await;
                        Err::<R, F>(boom("boom after the caller left"))
                    }
                })
                .await
                .map(|_| ())
        }
    });
    until("call started", || seen(&runs) == 1).await;
    caller.abort();
    aborted(caller).await;
    gate.notify_one();
    fx.flush().await;
    let b = parts(fx).await;
    assert_eq!(
        (b.unknown_calls, b.held_calls),
        (4, 0),
        "a panic with the caller gone settles Unknown"
    );
    assert_eq!(fx.ledger.admission(day(fx)).await.must().counted.at_most(), usd(400));
}

pub(super) async fn c46(fx: &Fixture) {
    // Every refusal drops the closure uncalled: the provider's dispatch count stays 0.
    let dispatches = count();
    let never_runs = |n: &Arc<std::sync::atomic::AtomicUsize>| {
        let n = n.clone();
        move || -> std::future::Ready<Result<R, F>> {
            // a NON-async fn dispatching in its synchronous prefix
            n.fetch_add(1, Ordering::SeqCst);
            std::future::ready(Ok(R(CallCost::free())))
        }
    };
    let mut spends: Vec<(&str, crate::spend::Spend)> = Vec::new();
    let paused = fx.ambient_payer(DayCap::Limited(Usd::ZERO)).await;
    spends.push(("PayerDay", fx.ambient_spend(paused, CancelCheck::never())));
    let a0 = fx.unit(Usd::ZERO, usd(1_000)).await;
    spends.push(("Allowance", fx.unit_spend(&a0)));
    let m0 = fx.unit(usd(1_000), Usd::ZERO).await;
    spends.push(("Meter", fx.unit_spend(&m0)));
    let tripped = fx.unit(usd(100_000), usd(100_000)).await;
    let s = fx.unit_spend(&tripped);
    s.pay(price(1), ok_with(CallCost::stated(usd(500)), &count()))
        .await
        .must();
    // `pay` returns before its settle: the overrun is booked by the settle, so the refusal below is
    // only owed once it has landed.
    fx.flush().await;
    spends.push(("Overrun", s.clone()));
    // A cap that already ended: the engine's seal, as a sweep or a returned closure would do it.
    let sealed = fx.unit(usd(100_000), usd(100_000)).await;
    fx.engine.seal(sealed.meter()).await.must();
    spends.push(("Sealed", fx.unit_spend(&sealed)));
    spends.push((
        "Cancelled",
        fx.ambient_spend(fx.default_payer, CancelCheck::from_fn(|| true)),
    ));
    for (what, spend) in &spends {
        let e = spend
            .pay(price(10), never_runs(&dispatches))
            .await
            .must_err();
        assert!(!matches!(e, PayError::Call { .. }), "{what}: {e:?}");
        if *what == "Sealed" {
            assert!(
                matches!(e, PayError::Stopped(Stopped::Sealed { .. })),
                "{e:?}"
            );
        }
    }
    // a reserve fault, a pay_once replay, a pay_once key owned by another payer
    fx.st.push(Script::FailNext {
        op: Op::Reserve,
        fault: LedgerFault::Unavailable,
    });
    assert!(fx
        .spend()
        .pay(price(10), never_runs(&dispatches))
        .await
        .is_err());
    let key = new_key();
    let ok_once = fx
        .spend()
        .pay_once(key, price(10), eff_with(CallCost::free(), &count()))
        .await
        .must();
    assert!(matches!(ok_once, Once::Sent(_)));
    let replay = fx
        .spend()
        .pay_once(key, price(10), {
            let n = dispatches.clone();
            move || -> std::future::Ready<Result<Eff, F>> {
                n.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(Eff(CallCost::free())))
            }
        })
        .await
        .must();
    assert!(matches!(replay, Once::Skipped(_)));
    let other = fx.ambient_payer(DayCap::Unmetered).await;
    let e = fx
        .ambient_spend(other, CancelCheck::never())
        .pay_once(key, price(10), {
            let n = dispatches.clone();
            move || -> std::future::Ready<Result<Eff, F>> {
                n.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(Eff(CallCost::free())))
            }
        })
        .await
        .must_err();
    assert!(matches!(
        e,
        PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { .. }))
    ));
    assert_eq!(
        seen(&dispatches),
        0,
        "the provider was never reached by a refused call"
    );
    // The admitted path dispatches once and the row is Stated.
    let b = fx
        .spend()
        .pay(price(10), {
            let n = dispatches.clone();
            move || -> std::future::Ready<Result<R, F>> {
                n.fetch_add(1, Ordering::SeqCst);
                std::future::ready(Ok(R(CallCost::stated(usd(4)))))
            }
        })
        .await
        .must();
    assert_eq!(seen(&dispatches), 1);
    assert_eq!(charge(fx, b.paid_ref.id()).await, Charge::Stated(usd(4)));
    // A lazy future built before pay and moved into the closure is harmless: dispatch 0 until it is polled.
    let lazy_runs = count();
    let fut = {
        let n = lazy_runs.clone();
        async move {
            n.fetch_add(1, Ordering::SeqCst);
            Ok::<R, F>(R(CallCost::free()))
        }
    };
    assert_eq!(seen(&lazy_runs), 0);
    fx.spend().pay(price(10), move || fut).await.must();
    assert_eq!(seen(&lazy_runs), 1);
}

pub(super) async fn c109(fx: &Fixture) {
    use crate::ids::WorkKey;
    use uuid::Uuid;

    // (a) Concurrent holds larger than actual spend on a tight cap wait for siblings to settle
    // instead of returning false OutOfMoney: 5 concurrent calls holding 25_000 uUSD each on a
    // 60_000 uUSD cap, each settling for 2_000 uUSD, ALL succeed.
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let akey = crate::fakes::test_allowance_key();
    let allowance = fx.allowance(payer, &akey, usd(60_000)).await.must();
    let ran = count();
    let report = allowance
        .with_work(&WorkKey::from(Uuid::new_v4()), |spend| {
            let ran = ran.clone();
            async move {
                let mut tasks = Vec::new();
                for _ in 0..5 {
                    let s = spend.clone();
                    let ran = ran.clone();
                    tasks.push(tokio::spawn(async move {
                        s.pay(price(25_000), move || async move {
                            tokio::time::sleep(Duration::from_millis(10)).await;
                            ran.fetch_add(1, Ordering::SeqCst);
                            Ok::<R, F>(R(CallCost::stated(usd(2_000))))
                        })
                        .await
                    }));
                }
                let mut ok = 0usize;
                for task in tasks {
                    task.await.must().must();
                    ok += 1;
                }
                ok
            }
        })
        .await
        .must();
    assert_eq!(report.value, 5, "all 5 concurrent calls should succeed after sibling settles");
    assert_eq!(seen(&ran), 5);
    fx.flush().await;

    // (b) High cap utilization on a $0.35-scale run: 20 concurrent calls holding 12_000 uUSD each
    // settling for 1_500 uUSD each against a 35_000 uUSD cap -> reaches 30_000 / 35_000 (>85%)
    // without stranding on temporary holds, then stops honestly once settled + asked > cap.
    let akey_small = crate::fakes::test_allowance_key();
    let small = fx.allowance(payer, &akey_small, usd(35_000)).await.must();
    let small_report = small
        .with_work(&WorkKey::from(Uuid::new_v4()), |spend| async move {
            let mut tasks = Vec::new();
            for _ in 0..20 {
                let s = spend.clone();
                tasks.push(tokio::spawn(async move {
                    s.pay(price(12_000), || async {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                        Ok::<R, F>(R(CallCost::stated(usd(1_500))))
                    })
                    .await
                }));
            }
            let mut succeeded = 0u64;
            let mut refused = 0u64;
            for task in tasks {
                match task.await.must() {
                    Ok(_) => succeeded += 1,
                    Err(PayError::OutOfMoney(_)) => refused += 1,
                    Err(other) => panic!("unexpected pay error: {other:?}"),
                }
            }
            (succeeded, refused)
        })
        .await
        .must();
    let (succeeded, refused) = small_report.value;
    // Cap 35_000, hold 12_000, cost 1_500: calls succeed while settled + 12_000 <= 35_000,
    // i.e. settled <= 23_000 => 16 calls (settled 24_000), then 4 honest refusals.
    assert_eq!(succeeded, 16, "expected 16 calls to fill cap up to 24_000+12_000 > 35_000");
    assert_eq!(refused, 4);
    fx.flush().await;

    // (c) Closed Unknown hold filling the cap returns OutOfMoney immediately (active_holds == 0).
    let akey_unk = crate::fakes::test_allowance_key();
    let unk = fx.allowance(payer, &akey_unk, usd(10_000)).await.must();
    let unk_report = unk
        .with_work(&WorkKey::from(Uuid::new_v4()), |spend| async move {
            let unknown_err = spend
                .pay(price(8_000), || async { Err::<R, F>(F(FailCost::unknown())) })
                .await
                .must_err();
            assert!(matches!(unknown_err, PayError::Call { .. }));
            tokio::time::timeout(
                Duration::from_secs(2),
                spend.pay(price(5_000), || async { Ok::<R, F>(R(CallCost::free())) }),
            )
            .await
        })
        .await
        .must();
    assert!(
        matches!(unk_report.value, Ok(Err(PayError::OutOfMoney(_)))),
        "closed Unknown hold must return OutOfMoney immediately without waiting: {:?}",
        unk_report.value
    );
    fx.flush().await;

    // (d) True exhaustion (settled + asked > cap) and cancellation while waiting both resolve
    // immediately without waiting for a parked sibling hold to finish.
    let akey_gate = crate::fakes::test_allowance_key();
    let gated_al = fx.allowance(payer, &akey_gate, usd(60_000)).await.must();
    let gate_report = gated_al
        .with_work(&WorkKey::from(Uuid::new_v4()), |spend| async move {
            // Spend 20_000 settled first (remaining headroom = 40_000).
            spend
                .pay(price(20_000), || async { Ok::<R, F>(R(CallCost::stated(usd(20_000)))) })
                .await
                .must();
            let started = Arc::new(tokio::sync::Notify::new());
            let release = Arc::new(tokio::sync::Notify::new());
            let (s_started, s_release, s1) = (started.clone(), release.clone(), spend.clone());
            let parked = tokio::spawn(async move {
                s1.pay(price(35_000), move || async move {
                    s_started.notify_one();
                    s_release.notified().await;
                    Ok::<R, F>(R(CallCost::stated(usd(1_000))))
                })
                .await
            });
            started.notified().await;

            // Ask for 45_000: even if parked 35_000 settled for $0, 20_000 + 45_000 > 60_000 -> immediate OutOfMoney!
            let impossible = tokio::time::timeout(
                Duration::from_secs(2),
                spend.pay(price(45_000), || async { Ok::<R, F>(R(CallCost::free())) }),
            )
            .await
            .must();
            assert!(matches!(impossible, Err(PayError::OutOfMoney(_))));

            // Ask for 20_000 on a cancellable Spend: could fit once parked settles, so it waits,
            // and Cancel::now() must wake it immediately with Stopped::Cancelled before release!
            let (cancellable, cancel) = spend.cancellable();
            let waiter = tokio::spawn(async move {
                cancellable
                    .pay(price(20_000), || async { Ok::<R, F>(R(CallCost::free())) })
                    .await
            });
            tokio::time::sleep(Duration::from_millis(20)).await;
            cancel.now();
            let cancelled = tokio::time::timeout(Duration::from_secs(2), waiter)
                .await
                .must()
                .must();
            assert!(matches!(cancelled, Err(PayError::Stopped(Stopped::Cancelled))));

            // Release the parked call so the cap closes cleanly.
            release.notify_one();
            parked.await.must().must();
        })
        .await
        .must();
    assert!(matches!(gate_report.cap_spent, crate::Spent::Sealed(_)));
    fx.flush().await;
    assert_eq!(
        fx.hub.route_holds_len(),
        0,
        "route_holds must prune cleanly once all holds and waiters exit (no memory leak)"
    );
}

/// C110 (`rootsignal#1372`):
/// (a) Under a `$0.40` soft allocation with a 90% hard child cap (`$0.36`, matching Scout's
///     `open_capped`), 30 concurrent `$0.014` holds (`$0.42 > $0.36`) settling to `$0.002` —
///     even when initial settles fail transiently and hand off to the async outbox — MUST wait
///     and ALL 30 MUST succeed with `$0.06` settled, `$0.00` overrun, and zero `OutOfMoney`.
/// (b) `Spend::should_wind_down()` on a soft allocation MUST ignore temporary `unconfirmed`
///     holds and return `true` ONLY once settled spend reaches the allocation cap.
pub(super) async fn c110(fx: &Fixture) {
    use crate::ids::WorkKey;
    use uuid::Uuid;

    let payer = fx.capped_payer(DayCap::Unmetered).await;

    // (a) 30 concurrent $0.014 holds ($0.42 total) under a $0.36 hard child cap, with 10 forced
    //     transient `Op::Settle` failures routing settlements through the async outbox!
    let akey = crate::fakes::test_allowance_key();
    let soft = fx.cap_ledger.allocation(payer, &akey, usd(400_000)).await.must();
    let root_key = WorkKey::from(Uuid::new_v4());
    let work = soft
        .work(&root_key, super::wallet::suite_authority(fx))
        .await
        .must();
    let scout_key = WorkKey::from(Uuid::new_v4());
    let scout_cap = work.cap(&scout_key, usd(360_000)).await.must();
    let spend = scout_cap.spend();

    for _ in 0..10 {
        fx.st.push(Script::FailNext {
            op: Op::Settle,
            fault: LedgerFault::Unavailable,
        });
    }

    let mut handles = Vec::with_capacity(30);
    for _ in 0..30 {
        let s = spend.clone();
        handles.push(tokio::spawn(async move {
            s.pay(price(14_000), || async {
                tokio::time::sleep(Duration::from_millis(8)).await;
                Ok::<R, F>(R(CallCost::stated(usd(2_000))))
            })
            .await
        }));
    }

    let mut succeeded = 0usize;
    for h in handles {
        let res = tokio::time::timeout(Duration::from_secs(10), h)
            .await
            .must_with("concurrent hold storm deadlocked")
            .must();
        assert!(
            res.is_ok(),
            "30 concurrent $0.014 holds settling to $0.002 under $0.36 cap must not hit false OutOfMoney: {res:?}"
        );
        succeeded += 1;
    }
    assert_eq!(succeeded, 30);

    fx.flush().await;
    let sum = scout_cap.close().await.must();
    match sum {
        crate::reads::Sum::Final { total, .. } => {
            assert_eq!(total, usd(60_000), "exact settled spend across 30 calls");
        }
        other => panic!("expected Final sum after flush, got {other:?}"),
    }
    let _ = work.close().await.must();
    assert_eq!(
        fx.hub.route_holds_len(),
        0,
        "route_holds must prune cleanly once outbox-settled holds finish"
    );

    // (b) `should_wind_down()` on a soft allocation ignores temporary unconfirmed holds and flips
    //     to `true` ONLY once settled spend reaches the allocation target.
    let akey_soft = crate::fakes::test_allowance_key();
    let soft_wd = fx
        .cap_ledger
        .allocation(payer, &akey_soft, usd(100_000))
        .await
        .must();
    let wd_work = soft_wd
        .work(&WorkKey::from(Uuid::new_v4()), super::wallet::suite_authority(fx))
        .await
        .must();
    let wd_spend = wd_work.spend();

    let started = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let (s_started, s_release, s_bg) = (started.clone(), release.clone(), wd_spend.clone());
    let parked = tokio::spawn(async move {
        s_bg.pay(price(100_000), move || async move {
            s_started.notify_one();
            s_release.notified().await;
            Ok::<R, F>(R(CallCost::stated(usd(20_000))))
        })
        .await
    });
    started.notified().await;

    assert_eq!(
        wd_spend.should_wind_down().await,
        Ok(false),
        "temporary unconfirmed hold reaching cap must NOT trip should_wind_down()"
    );
    release.notify_one();
    parked.await.must().must();
    fx.flush().await;
    assert_eq!(
        wd_spend.should_wind_down().await,
        Ok(false),
        "$0.02 settled < $0.10 cap must stay false"
    );

    wd_spend
        .pay(price(80_000), || async {
            Ok::<R, F>(R(CallCost::stated(usd(80_000))))
        })
        .await
        .must();
    fx.flush().await;
    assert_eq!(
        wd_spend.should_wind_down().await,
        Ok(true),
        "$0.10 settled >= $0.10 cap must wind down honestly"
    );
    let _ = wd_work.close().await.must();
    fx.flush().await;
    assert_eq!(fx.hub.route_holds_len(), 0);
}
