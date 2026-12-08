//! C05, C06, C22, C23, C31, C37, C50: admission, refusal order, Rule I.

use std::sync::atomic::Ordering;
use std::sync::Arc;

use futures_util::future::join_all;
use tokio::sync::Notify;
use uuid::Uuid;

use crate::config::CancelCheck;
use crate::cost::{CallCost, Once, Prior, Undecided};
use crate::engine::{
    Attempt, Delivery, Engine, NotSent, Reserve, ReserveError, Returned, Route, Voided,
};
use crate::errors::{LedgerFault, Limit, Misuse, PayError, Stopped};
use crate::fakes::{Op, Script};
use crate::ids::{AmbientPayer, DayCap, ReservationId, SealReason, WorkKey};
use crate::reads::{Charge, Counted, ReplayTo, Scope};
use crate::usd::Usd;

use super::fixture::{Fixture, Unit};
use super::kit::*;

fn exhausted(r: Result<Reserve, ReserveError>) -> crate::errors::Exhausted {
    match r.must_with("a refusal is Ok at the engine") {
        Reserve::Exhausted(e) => e,
        other => panic!("expected a refusal, got {other:?}"),
    }
}

pub(super) async fn c05(fx: &Fixture) {
    // 64 concurrent reserves of h against a cap of 10 h: exactly 10 are admitted and the counter
    // never crosses the cap, at all three levels. Check-then-insert (v1) fails this.
    const H: i64 = 1_000;
    let payer = fx.capped_payer(DayCap::Limited(usd(10 * H))).await;
    let unit = fx.unit_for(payer, usd(10 * H), usd(10 * H)).await;
    let route = unit.route();
    let results = join_all(
        (0..64).map(|_| async move { reserve_raw(fx, &route, new_key(), hold(H)).await.1 }),
    )
    .await;
    let admitted = results
        .iter()
        .filter(|r| matches!(r, Ok(Reserve::Admitted(_))))
        .count();
    assert_eq!(admitted, 10);
    for r in results
        .iter()
        .filter(|r| !matches!(r, Ok(Reserve::Admitted(_))))
    {
        assert!(matches!(r, Ok(Reserve::Exhausted(_))), "{r:?}");
    }
    for of in [
        Counted::Meter(unit.meter()),
        Counted::Allowance(unit.allowance()),
    ] {
        let a = fx.ledger.admission_at(of).await.must();
        assert_eq!(a.counted.at_most(), usd(10 * H), "{of:?}");
    }
    let a = fx
        .ledger
        .admission(Scope::PayerDay {
            payer: payer.into(),
            day: today(fx),
        })
        .await
        .must();
    assert_eq!(a.counted.at_most(), usd(10 * H), "the payer's day");
    // The ambient route holds the day cap the same way.
    let p = fx.ambient_payer(DayCap::Limited(usd(10 * H))).await;
    let amb = Route::Ambient(p);
    let results =
        join_all((0..64).map(|_| async move { reserve_raw(fx, &amb, new_key(), hold(H)).await.1 }))
            .await;
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Ok(Reserve::Admitted(_))))
            .count(),
        10
    );
    assert_eq!(counted_day(fx, p).await.counted.at_most(), usd(10 * H));

    // A nested cap: the call is counted on EVERY meter of the chain, and the leaf's max is what
    // the race is run against; the root's counter covers the leaf.
    let nested = fx.unit(usd(100 * H), usd(10 * H)).await;
    assert_ne!(
        nested.root,
        nested.meter(),
        "the unit's route is a nested cap"
    );
    let route = nested.route();
    let results = join_all(
        (0..64).map(|_| async move { reserve_raw(fx, &route, new_key(), hold(H)).await.1 }),
    )
    .await;
    assert_eq!(
        results
            .iter()
            .filter(|r| matches!(r, Ok(Reserve::Admitted(_))))
            .count(),
        10
    );
    for meter in [nested.root, nested.meter()] {
        let a = fx.ledger.admission_at(Counted::Meter(meter)).await.must();
        assert_eq!(a.counted.at_most(), usd(10 * H), "{meter:?}");
    }
    let a = fx
        .ledger
        .admission_at(Counted::Allowance(nested.allowance()))
        .await
        .must();
    assert_eq!(a.counted.at_most(), usd(10 * H));
}

pub(super) async fn c06(fx: &Fixture) {
    // PayerDay: its own Limit and the right Fill (settled + unconfirmed == counted).
    let p = fx.ambient_payer(DayCap::Limited(usd(1_000))).await;
    let amb = Route::Ambient(p);
    let e = exhausted(reserve_raw(fx, &amb, new_key(), hold(1_001)).await.1);
    assert_eq!(e.limit, Limit::PayerDay);
    assert_eq!(
        (e.cap, e.settled, e.unconfirmed, e.asked),
        (usd(1_000), Usd::ZERO, Usd::ZERO, usd(1_001))
    );
    let open = admit(fx, &amb, 400).await;
    let done = admit(fx, &amb, 200).await;
    settle(fx, &done, stated(100)).await.must();
    let e = exhausted(reserve_raw(fx, &amb, new_key(), hold(600)).await.1);
    assert_eq!((e.settled, e.unconfirmed), (usd(100), usd(400)));
    assert_eq!(
        e.settled.micro_usd() + e.unconfirmed.micro_usd(),
        500
    );
    // `settled` includes an unclaimed charge, a free row and overrun excess.
    settle(
        fx,
        &open,
        stated_as(150, Delivery::Unreceived, Returned::Ok, false),
    )
    .await
    .must();
    let free = admit(fx, &amb, 50).await;
    settle(fx, &free, stated(0)).await.must();
    let over = admit(fx, &amb, 10).await;
    settle(fx, &over, stated(60)).await.must();
    let e = exhausted(reserve_raw(fx, &amb, new_key(), hold(900)).await.1);
    assert_eq!(
        (e.settled, e.unconfirmed),
        (usd(100 + 150 + 60), Usd::ZERO)
    );

    // Allowance, Meter: each refuses with its own Limit and the right cap.
    let al = fx.unit(usd(1_000), usd(10_000)).await;
    let e = exhausted(reserve_raw(fx, &al.route(), new_key(), hold(1_001)).await.1);
    assert_eq!((e.limit, e.cap), (Limit::Allowance, usd(1_000)));
    let me = fx.unit(usd(10_000), usd(1_000)).await;
    let e = exhausted(reserve_raw(fx, &me.route(), new_key(), hold(1_001)).await.1);
    assert_eq!((e.limit, e.cap), (Limit::Meter, usd(1_000)));

    // Precedence: Meter (leaf upward) before Allowance before PayerDay, each pair tripped together.
    let both = fx.unit(usd(1_000), usd(1_000)).await;
    let tight = fx.engine.open_nested(both.root, usd(1_000), None).await.must();
    let e = exhausted(
        reserve_raw(fx, &Route::Cap(tight), new_key(), hold(1_001))
            .await
            .1,
    );
    assert_eq!(
        (e.limit, e.cap),
        (Limit::Meter, usd(1_000)),
        "a nested cap as tight as its allowance is refused as the Meter"
    );
    let chain = fx.unit(usd(10_000), usd(600)).await;
    let leaf = fx.engine.open_nested(chain.meter(), usd(300), None).await.must();
    let e = exhausted(
        reserve_raw(fx, &Route::Cap(leaf), new_key(), hold(700))
            .await
            .1,
    );
    assert_eq!(
        (e.limit, e.cap),
        (Limit::Meter, usd(300)),
        "the leaf is checked before the cap above it, though 700 also exceeds that one"
    );
    let payer = fx.capped_payer(DayCap::Limited(usd(1_000))).await;
    let ad = fx.unit_for(payer, usd(1_000), usd(5_000)).await;
    let e = exhausted(reserve_raw(fx, &ad.route(), new_key(), hold(1_001)).await.1);
    assert_eq!((e.limit, e.cap), (Limit::Allowance, usd(1_000)));
    let day = fx.unit_for(payer, usd(9_000), usd(9_000)).await;
    let e = exhausted(
        reserve_raw(fx, &day.route(), new_key(), hold(1_001))
            .await
            .1,
    );
    assert_eq!((e.limit, e.cap), (Limit::PayerDay, usd(1_000)));

    // Overrun beats Meter, and its fill is the meter's with asked = the refused hold. A root cap
    // has no max of its own, so its fill cap is the allowance cap.
    let ov = fx.unit(usd(100_000), usd(1_000)).await;
    let r = ov.route();
    let x = admit(fx, &r, 100).await;
    settle(fx, &x, stated(300)).await.must();
    let e = exhausted(reserve_raw(fx, &r, new_key(), hold(5_000)).await.1);
    assert_eq!(e.limit, Limit::Overrun);
    assert_eq!((e.cap, e.asked), (usd(1_000), usd(5_000)));
    let root_ov = fx.unit(usd(50_000), usd(50_000)).await;
    let x = admit(fx, &root_ov.route(), 100).await;
    settle(fx, &x, stated(300)).await.must();
    let e = exhausted(
        reserve_raw(fx, &root_ov.route(), new_key(), hold(7))
            .await
            .1,
    );
    assert_eq!(e.limit, Limit::Overrun);
    assert_eq!((e.cap, e.asked), (usd(50_000), usd(7)));

    // Sealed beats Overrun, Meter and Allowance: a call is Sealed even when it would also have
    // overrun the cap and exhausted it. The state is read from the LEAF, so sealing the nested
    // cap alone refuses calls through it while its root still admits.
    fx.engine.seal(ov.root).await.must();
    let (_a, got) = reserve_raw(fx, &r, new_key(), hold(5_000)).await;
    assert!(
        matches!(got, Ok(Reserve::Sealed(SealReason::Finished))),
        "{got:?}"
    );
    let part = fx.unit(usd(10_000), usd(100)).await;
    fx.engine.seal(part.meter()).await.must();
    let (_a, got) = reserve_raw(fx, &part.route(), new_key(), hold(1)).await;
    assert!(
        matches!(got, Ok(Reserve::Sealed(SealReason::Finished))),
        "{got:?}"
    );
    admit(fx, &Route::Cap(part.root), 1).await;
    // A sweep's seal says so.
    let swept = fx.unit(usd(10_000), usd(10_000)).await;
    assert_eq!(
        fx.ledger.seal_swept(&swept.key).await.must(),
        crate::reads::Applied::Now
    );
    let (_a, got) = reserve_raw(fx, &swept.route(), new_key(), hold(1)).await;
    assert!(
        matches!(got, Ok(Reserve::Sealed(SealReason::Swept))),
        "{got:?}"
    );

    // The pre checks come before the owner check: an undeclared ambient payer and an unknown meter.
    let ghost = Route::Ambient(AmbientPayer::named("never declared"));
    let (_a, got) = reserve_raw(fx, &ghost, new_key(), hold(1)).await;
    assert!(
        matches!(got, Err(ReserveError::Misuse(Misuse::UnknownPayer { .. }))),
        "{got:?}"
    );
    // A cap row that is not there is the ledger lying (budget opens every cap itself), so it is a
    // `Bug` naming the meter table, not a caller's `Misuse`.
    let nometer = Route::Cap(WorkKey::from_test_name("never opened").meter());
    let (_a, got) = reserve_raw(fx, &nometer, new_key(), hold(1)).await;
    assert!(
        matches!(got, Err(ReserveError::Ledger(LedgerFault::Bug { table: Some("meter"), .. }))),
        "{got:?}"
    );
    // ... even for a key some other owner holds.
    let held = admit(fx, &amb, 10).await;
    let (_a, got) = reserve_raw(fx, &nometer, held.id, hold(1)).await;
    assert!(
        matches!(got, Err(ReserveError::Ledger(LedgerFault::Bug { table: Some("meter"), .. }))),
        "{got:?}"
    );

    // A Spend kept past its cap's seal retrying an EXISTING key gets a replay (`Skipped` through
    // pay_once), a NEW key gets Sealed: identity precedes lifecycle, on purpose.
    let u = fx.unit(usd(100_000), usd(100_000)).await;
    let kept = admit(fx, &u.route(), 100).await;
    fx.engine.seal(u.root).await.must();
    let (_a, got) = reserve_raw(fx, &u.route(), kept.id, hold(100)).await;
    assert!(matches!(got, Ok(Reserve::Replayed(_))), "{got:?}");
    let (_a, got) = reserve_raw(fx, &u.route(), new_key(), hold(100)).await;
    assert!(
        matches!(got, Ok(Reserve::Sealed(SealReason::Finished))),
        "{got:?}"
    );
    let stale = fx.unit_spend(&u);
    let n = count();
    match stale
        .pay_once(kept.id, price(100), eff_with(CallCost::free(), &n))
        .await
        .must()
    {
        Once::Skipped(used) => assert_eq!(used.prior, Prior::Undecided(Undecided::InFlight)),
        Once::Sent(_) => panic!("a replay never dispatches"),
    }
    let e = stale
        .pay_once(new_key(), price(100), eff_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(
        matches!(
            e,
            PayError::Stopped(Stopped::Sealed {
                reason: SealReason::Finished
            })
        ),
        "{e:?}"
    );
    assert_eq!(seen(&n), 0, "neither call invoked its closure");
}

pub(super) async fn c22(fx: &Fixture) {
    // An undeclared ambient payer: pay and today give UnknownPayer, and nothing is created.
    let ghost = AmbientPayer::from_test_name(&format!("ghost-{}", Uuid::new_v4()));
    let n = count();
    let e = fx
        .ambient_spend(ghost, CancelCheck::never())
        .pay(price(5), ok_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(
        matches!(
            e,
            PayError::Stopped(Stopped::Misuse(Misuse::UnknownPayer { .. }))
        ),
        "{e:?}"
    );
    assert_eq!(seen(&n), 0, "the closure is dropped uncalled");
    assert!(matches!(
        fx.ledger.today(ghost.into()).await,
        Err(crate::errors::ReadError::UnknownPayer(_))
    ));

    // set_day_cap below spend: the next reserve is PayerDay; it applies mid-day.
    let p = fx.ambient_payer(DayCap::Limited(usd(10_000))).await;
    let amb = Route::Ambient(p);
    let r = admit(fx, &amb, 5_000).await;
    settle(fx, &r, stated(5_000)).await.must();
    fx.ledger
        .set_day_cap(p.into(), DayCap::Limited(usd(1_000)))
        .await
        .must();
    assert_eq!(
        exhausted(reserve_raw(fx, &amb, new_key(), hold(1)).await.1).limit,
        Limit::PayerDay
    );
    // Unmetered never refuses at the day level and keeps counters.
    fx.ledger
        .set_day_cap(p.into(), DayCap::Unmetered)
        .await
        .must();
    admit(fx, &amb, 1_000_000_000).await;
    assert_eq!(counted_day(fx, p).await.counted.at_most(), usd(1_000_000_000 + 5_000));
    // A cap of zero pauses a payer; set_day_cap never creates a payer.
    fx.ledger
        .set_day_cap(p.into(), DayCap::Limited(Usd::ZERO))
        .await
        .must();
    assert_eq!(
        exhausted(reserve_raw(fx, &amb, new_key(), hold(1)).await.1).limit,
        Limit::PayerDay
    );
    let nobody = crate::fakes::test_payer();
    assert!(matches!(
        fx.ledger
            .set_day_cap(nobody.into(), DayCap::Unmetered)
            .await,
        Err(crate::errors::SetupError::UnknownPayer(_))
    ));
    // The cap route derives its payer: the unit's rows show on the capped payer's day, and the
    // payer's day cap brakes the unit.
    let u = fx.unit(usd(10_000), usd(10_000)).await;
    admit(fx, &u.route(), 700).await;
    let t = fx.ledger.today(u.payer.into()).await.must();
    assert_eq!(t.buckets.sum().bounds_usd().1, usd(700));
    let payer = fx.capped_payer(DayCap::Limited(usd(5_000))).await;
    let braked = fx.unit_for(payer, usd(100_000), usd(100_000)).await;
    admit(fx, &braked.route(), 4_000).await;
    fx.ledger
        .set_day_cap(payer.into(), DayCap::Limited(usd(1_000)))
        .await
        .must();
    let e = exhausted(reserve_raw(fx, &braked.route(), new_key(), hold(1)).await.1);
    assert_eq!(
        (e.limit, e.cap, e.unconfirmed),
        (Limit::PayerDay, usd(1_000), usd(4_000))
    );
    assert_eq!(
        fx.ledger.today(payer.into()).await.must().remaining(),
        crate::reads::Remaining::Over(usd(3_000))
    );
}

pub(super) async fn c23(fx: &Fixture) {
    // A hold equal to the remaining headroom is admitted; one micro-dollar more is refused, at
    // each of the three levels.
    for level in [Limit::Meter, Limit::Allowance, Limit::PayerDay] {
        let payer = fx
            .capped_payer(if level == Limit::PayerDay {
                DayCap::Limited(usd(1_000))
            } else {
                DayCap::Unmetered
            })
            .await;
        let (cap, max) = match level {
            Limit::Allowance => (1_000, 9_000),
            Limit::Meter => (9_000, 1_000),
            _ => (9_000, 9_000),
        };
        let u = fx.unit_for(payer, usd(cap), usd(max)).await;
        let route = u.route();
        admit(fx, &route, 400).await;
        let refused = exhausted(reserve_raw(fx, &route, new_key(), hold(601)).await.1);
        assert_eq!(refused.limit, level);
        admit(fx, &route, 600).await;
        assert_eq!(
            exhausted(reserve_raw(fx, &route, new_key(), hold(1)).await.1).limit,
            level
        );
    }
}

pub(super) async fn c37(fx: &Fixture) {
    // The refusal says why: fill a cap with open holds, and the refusal shows unconfirmed > 0 and
    // settled < cap; settle them for less and the same reserve is admitted.
    let p = fx.ambient_payer(DayCap::Limited(usd(1_000))).await;
    let amb = Route::Ambient(p);
    let a = admit(fx, &amb, 500).await;
    let b = admit(fx, &amb, 500).await;
    let e = exhausted(reserve_raw(fx, &amb, new_key(), hold(400)).await.1);
    assert!(
        e.unconfirmed > Usd::ZERO && e.settled < e.cap,
        "{e:?}"
    );
    settle(fx, &a, stated(100)).await.must();
    settle(fx, &b, stated(100)).await.must();
    admit(fx, &amb, 400).await;
    // Unknown holds stay in `unconfirmed` until corrected; an unclaimed charge is in `settled`.
    let c = admit(fx, &amb, 300).await;
    settle(fx, &c, unknown(None)).await.must();
    let d = admit(fx, &amb, 100).await;
    settle(
        fx,
        &d,
        stated_as(100, Delivery::Unreceived, Returned::Ok, false),
    )
    .await
    .must();
    let e = exhausted(reserve_raw(fx, &amb, new_key(), hold(900)).await.1);
    assert_eq!((e.settled, e.unconfirmed), (usd(300), usd(700)));
    settle(fx, &c, stated(10)).await.must();
    let e = exhausted(reserve_raw(fx, &amb, new_key(), hold(900)).await.1);
    assert_eq!((e.settled, e.unconfirmed), (usd(310), usd(400)));

    // The same story at the allowance, where it is the allowance's own cap that says why.
    let u = fx.unit(usd(1_000), usd(1_000)).await;
    let (a, b) = (
        admit(fx, &u.route(), 500).await,
        admit(fx, &u.route(), 500).await,
    );
    let e = exhausted(reserve_raw(fx, &u.route(), new_key(), hold(400)).await.1);
    assert_eq!(e.limit, Limit::Allowance);
    assert!(
        e.unconfirmed > Usd::ZERO && e.settled < e.cap,
        "{e:?}"
    );
    settle(fx, &a, stated(100)).await.must();
    settle(fx, &b, stated(100)).await.must();
    admit(fx, &u.route(), 400).await;
}

fn gate_closure(
    gate: &Arc<Notify>,
    runs: &Arc<std::sync::atomic::AtomicUsize>,
    cost: CallCost,
) -> impl FnOnce() -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<Eff, F>> + Send>>
       + Send
       + 'static {
    let (gate, runs) = (gate.clone(), runs.clone());
    move || {
        Box::pin(async move {
            runs.fetch_add(1, Ordering::SeqCst);
            gate.notified().await;
            Ok(Eff(cost))
        })
    }
}

async fn wait_held(fx: &Fixture, id: ReservationId) {
    within("the row never became Held", async {
        loop {
            if let Ok(c) = fx.ledger.cost_of(&[id]).await {
                if matches!(c.first(), Some(Some(Charge::Held(_)))) {
                    return;
                }
            }
            tokio::task::yield_now().await;
            tokio::time::sleep(std::time::Duration::from_millis(1)).await;
        }
    })
    .await;
}

pub(super) async fn c31(fx: &Fixture) {
    // The same id reserved concurrently five times (same owner): one row, one Admitted, four
    // Replayed; no ticket on a replay, whatever the hold.
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let amb = Route::Ambient(p);
    let id = new_key();
    let results =
        join_all((0..5).map(|i| async move { reserve_raw(fx, &amb, id, hold(100 + i)).await.1 }))
            .await;
    let admitted = results
        .iter()
        .filter(|r| matches!(r, Ok(Reserve::Admitted(_))))
        .count();
    let replayed = results
        .iter()
        .filter(|r| matches!(r, Ok(Reserve::Replayed(_))))
        .count();
    assert_eq!((admitted, replayed), (1, 4), "{results:?}");
    assert_eq!(
        fx.ledger
            .spend(Scope::PayerDay {
                payer: p.into(),
                day: today(fx)
            })
            .await
            .must()
            .parts()
            .reservations,
        1
    );

    // A replay after the meter filled is still a replay.
    let u = fx.unit(usd(1_000), usd(1_000)).await;
    let route = u.route();
    let held = admit(fx, &route, 1_000).await;
    let (_a, again) = reserve_raw(fx, &route, held.id, hold(1_000)).await;
    assert!(matches!(again, Ok(Reserve::Replayed(r)) if r.charge == Charge::Held(usd(1_000))));

    // Through pay_once: a second call on a held id is Skipped and the closure never runs; two
    // concurrent calls under one key dispatch exactly once.
    let key = new_key();
    let (g, runs) = (Arc::new(Notify::new()), count());
    let spend = fx.ambient_spend(p, CancelCheck::never());
    let first = tokio::spawn({
        let spend = spend.clone();
        let (g, runs) = (g.clone(), runs.clone());
        async move {
            spend
                .pay_once(
                    key,
                    price(100),
                    gate_closure(&g, &runs, CallCost::stated(usd(50))),
                )
                .await
        }
    });
    wait_held(fx, key).await;
    let n = count();
    let second = spend
        .pay_once(key, price(999), eff_with(CallCost::free(), &n))
        .await
        .must();
    match second {
        Once::Skipped(u) => assert_eq!(u.prior, Prior::Undecided(Undecided::InFlight)),
        Once::Sent(_) => panic!("a held key must not dispatch"),
    }
    assert_eq!(seen(&n), 0);
    g.notify_one();
    assert!(matches!(first.await.must().must(), Once::Sent(_)));
    assert_eq!(seen(&runs), 1);
    fx.flush().await;

    // FAULT IN THE LOSING RACER: A is admitted and parked at its dispatch gate; B runs with a
    // reserve that faults. B's void answers NotYours on A's open row; A still dispatches once.
    for fault_script in [
        Script::FailNext {
            op: Op::Reserve,
            fault: LedgerFault::Busy {
                sqlstate: crate::errors::Sqlstate::NotReported,
            },
        },
        Script::FailAfterCommit {
            op: Op::Reserve,
            fault: LedgerFault::Unavailable,
        },
    ] {
        let key = new_key();
        let (g, runs) = (Arc::new(Notify::new()), count());
        let a = tokio::spawn({
            let spend = spend.clone();
            let (g, runs) = (g.clone(), runs.clone());
            async move {
                spend
                    .pay_once(
                        key,
                        price(100),
                        gate_closure(&g, &runs, CallCost::stated(usd(60))),
                    )
                    .await
            }
        });
        wait_held(fx, key).await;
        fx.st.push(fault_script);
        let nb = count();
        let b = spend
            .pay_once(key, price(100), eff_with(CallCost::stated(usd(1)), &nb))
            .await;
        match b {
            Err(PayError::Stopped(Stopped::LedgerDown { id, .. })) => assert_eq!(id, key.uuid()),
            other => panic!("expected LedgerDown, got {other:?}"),
        }
        assert_eq!(seen(&nb), 0);
        assert!(
            matches!(charge(fx, key).await, Charge::Held(_)),
            "B's void must not release A's live hold"
        );
        g.notify_one();
        assert!(matches!(a.await.must().must(), Once::Sent(_)));
        assert_eq!(seen(&runs), 1);
        fx.flush().await;
        assert_eq!(charge(fx, key).await, Charge::Stated(usd(60)));
    }

    // MIRROR: B's reserve committed (FailAfterCommit) and A races it: B voids its own row; A and
    // B both end with a closure count of 0 and are told Voided{retry_under}.
    let key = new_key();
    fx.st.push(Script::FailAfterCommit {
        op: Op::Reserve,
        fault: LedgerFault::Unavailable,
    });
    let nb = count();
    let b = spend
        .pay_once(key, price(100), eff_with(CallCost::stated(usd(1)), &nb))
        .await;
    assert!(
        matches!(b, Err(PayError::Stopped(Stopped::LedgerDown { .. }))),
        "{b:?}"
    );
    fx.flush().await;
    let na = count();
    match spend
        .pay_once(key, price(100), eff_with(CallCost::stated(usd(1)), &na))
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
    assert_eq!((seen(&na), seen(&nb)), (0, 0));
}

type OnceResult = Result<Once<Eff>, PayError<F>>;

/// A retry that must be refused as someone else's key: no dispatch, no `paid_ref`.
fn assert_elsewhere(what: &str, got: OnceResult, key: ReservationId) {
    let e = got.must_err();
    assert!(
        matches!(&e, PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { key: k })) if *k == key.uuid()),
        "{what}: {e:?}"
    );
    assert!(e.paid_ref().is_none(), "{what}");
}

/// A retry by the same owner: a replay, never a dispatch.
fn assert_used(what: &str, got: OnceResult) -> Prior {
    match got.must() {
        Once::Skipped(u) => u.prior,
        Once::Sent(_) => panic!("{what}: the same owner must meet a replay"),
    }
}

async fn once(
    spend: &crate::spend::Spend,
    key: ReservationId,
    n: &Arc<std::sync::atomic::AtomicUsize>,
) -> OnceResult {
    spend
        .pay_once(key, price(100), eff_with(CallCost::free(), n))
        .await
}

/// What a counter or a row could show of a retry that must change nothing.
async fn footprint(
    fx: &Fixture,
    u: &Unit,
) -> (crate::reads::Admission, crate::reads::Admission, u64) {
    (
        fx.ledger.admission_at(Counted::Meter(u.root)).await.must(),
        fx.ledger
            .admission_at(Counted::Allowance(u.allowance()))
            .await
            .must(),
        fx.ledger
            .spend_at(Counted::Allowance(u.allowance()))
            .await
            .must()
            .parts()
            .reservations,
    )
}

pub(super) async fn c50(fx: &Fixture) {
    // The owner of a key is (payer, allowance): the payer and the allowance of the call that first
    // used it, whatever the attempt, cap or nesting level.
    let a = fx.ambient_payer(DayCap::Unmetered).await;
    let b = fx.ambient_payer(DayCap::Unmetered).await;
    let u1 = fx.unit(usd(1_000), usd(1_000)).await;
    let u2 = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let same_payer_other_allowance = fx.unit_for(u1.payer, usd(1_000_000), usd(1_000_000)).await;
    let nested = fx.engine.open_nested(u1.root, usd(500), None).await.must();
    let n = count();
    let spend1 = fx.unit_spend(&u1);
    let key = new_key();
    assert!(matches!(once(&spend1, key, &n).await.must(), Once::Sent(_)));
    assert_eq!(seen(&n), 1);
    fx.flush().await;
    let before = footprint(fx, &u1).await;

    // A different owner is refused: another payer, another allowance (of another payer, and of
    // the SAME payer), and an ambient route where the first was a cap route.
    let strangers: Vec<(&str, crate::spend::Spend)> = vec![
        (
            "another ambient payer",
            fx.ambient_spend(b, CancelCheck::never()),
        ),
        (
            "an ambient route",
            fx.ambient_spend(a, CancelCheck::never()),
        ),
        ("another payer's allowance", fx.unit_spend(&u2)),
        (
            "another allowance of the same payer",
            fx.unit_spend(&same_payer_other_allowance),
        ),
    ];
    for (what, spend) in &strangers {
        assert_elsewhere(what, once(spend, key, &n).await, key);
    }
    assert_eq!(seen(&n), 1, "no retry dispatched");
    assert_eq!(
        footprint(fx, &u1).await,
        before,
        "a refusal touches nothing"
    );

    // The same owner is a replay: the same cap, a nested cap under it, and ANOTHER attempt of the
    // same allowance (a new WorkKey: the crash-loop rerun, which must not re-send).
    let (_key2, again) = fx.another_attempt(&u1).await;
    let owners: Vec<(&str, crate::spend::Spend)> = vec![
        ("the same cap", fx.unit_spend(&u1)),
        ("a nested cap under it", fx.cap_spend(nested)),
        ("another attempt of the allowance", fx.cap_spend(again)),
    ];
    for (what, spend) in &owners {
        let prior = assert_used(what, once(spend, key, &n).await);
        assert_eq!(prior, Prior::Billed(Usd::ZERO), "{what}");
    }
    assert_eq!(seen(&n), 1);
    assert_eq!(footprint(fx, &u1).await, before, "a replay touches nothing");

    // Also when the first allowance is full and when its cap is sealed.
    spend1
        .pay(price(1_000), ok_with(CallCost::stated(usd(1_000)), &n))
        .await
        .must();
    fx.flush().await;
    let full = footprint(fx, &u1).await;
    assert_eq!(full.1.counted.at_most(), usd(1_000), "the allowance is full");
    fx.engine.seal(u1.root).await.must();
    for (what, spend) in &strangers {
        assert_elsewhere(
            &format!("{what}, owner full and sealed"),
            once(spend, key, &n).await,
            key,
        );
    }
    for (what, spend) in &owners {
        assert_used(
            &format!("{what}, full and sealed"),
            once(spend, key, &n).await,
        );
    }
    assert_eq!(footprint(fx, &u1).await, full);

    // A tombstone and a replay row keep their owner.
    let tomb = new_key();
    let void_of = NotSent::by_attempt(&Attempt::new());
    assert_eq!(
        fx.engine
            .void(tomb, hold(100), &Route::Cap(u2.root), void_of)
            .await
            .must(),
        Voided::Tombstoned
    );
    assert_elsewhere(
        "a tombstone",
        once(&fx.unit_spend(&u1), tomb, &n).await,
        tomb,
    );
    let (_key3, u2_again) = fx.another_attempt(&u2).await;
    assert_eq!(
        assert_used(
            "a tombstone, same owner",
            once(&fx.cap_spend(u2_again), tomb, &n).await
        ),
        Prior::Voided {
            retry_under: tomb.successor()
        }
    );
    let rep = new_key();
    fx.ledger
        .record_replay(crate::ids::ReplayId::of_reservation(rep), ReplayTo::Cap(u2.key), usd(5))
        .await
        .must();
    assert_elsewhere(
        "a replay row",
        once(&fx.unit_spend(&u1), rep, &n).await,
        rep,
    );
    assert_elsewhere(
        "a replay row, ambient route",
        once(&fx.ambient_spend(a, CancelCheck::never()), rep, &n).await,
        rep,
    );
    let e = once(&fx.unit_spend(&u2), rep, &n).await.must_err();
    assert!(
        matches!(e, PayError::Stopped(Stopped::Misuse(Misuse::KeyIsReplay { key })) if key == rep.uuid()),
        "{e:?}"
    );

    // The ambient owner is (payer, none): the same ambient payer is a replay, another payer or a
    // cap route is a stranger.
    let akey = new_key();
    assert!(matches!(
        once(&fx.ambient_spend(a, CancelCheck::never()), akey, &n)
            .await
            .must(),
        Once::Sent(_)
    ));
    fx.flush().await;
    assert_eq!(
        assert_used(
            "the same ambient payer",
            once(&fx.ambient_spend(a, CancelCheck::never()), akey, &n).await
        ),
        Prior::Billed(Usd::ZERO)
    );
    assert_elsewhere(
        "ambient vs another ambient payer",
        once(&fx.ambient_spend(b, CancelCheck::never()), akey, &n).await,
        akey,
    );
    assert_elsewhere(
        "ambient vs a cap",
        once(&fx.unit_spend(&u2), akey, &n).await,
        akey,
    );

    // Two payers racing the same K: exactly one admitted, the other KeyOwnedElsewhere, one row.
    for (x, y) in [
        (
            fx.ambient_spend(a, CancelCheck::never()),
            fx.ambient_spend(b, CancelCheck::never()),
        ),
        (
            fx.unit_spend(&u2),
            fx.unit_spend(&same_payer_other_allowance),
        ),
    ] {
        let race = new_key();
        let (rx, ry) = futures_util::future::join(once(&x, race, &n), once(&y, race, &n)).await;
        let sent = [&rx, &ry]
            .iter()
            .filter(|r| matches!(r, Ok(Once::Sent(_))))
            .count();
        let elsewhere = [&rx, &ry]
            .iter()
            .filter(|r| {
                matches!(
                    r,
                    Err(PayError::Stopped(Stopped::Misuse(
                        Misuse::KeyOwnedElsewhere { .. }
                    )))
                )
            })
            .count();
        assert_eq!((sent, elsewhere), (1, 1), "{rx:?} {ry:?}");
        let rows = fx.ledger.cost_of(&[race]).await.must();
        assert_eq!(rows.len(), 1);
    }
}
