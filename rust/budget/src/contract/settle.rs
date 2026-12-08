//! C01-C04, C07, C08, C14, C15, C25: settle, unknown, overrun, void, midnight.

use crate::cost::{CallCost, FailCost};
use crate::engine::{
    Charged, Delivery, Ended, Engine, Reserve, Returned, Route, SettleError, Settlement, Ticket, Voided,
};
use crate::errors::{Limit, PayError};
use crate::ids::{AmbientPayer, DayCap, PaidRef};
use crate::reads::{Charge, Counted, Scope};
use crate::usd::Usd;

use super::fixture::Fixture;
use super::kit::*;

async fn day_payer(fx: &Fixture, cap: i64) -> (AmbientPayer, Route) {
    let p = fx.ambient_payer(DayCap::Limited(usd(cap))).await;
    (p, Route::Ambient(p))
}

pub(super) async fn c01(fx: &Fixture) {
    let (p, route) = day_payer(fx, 1_000_000).await;
    let r = admit(fx, &route, 250_000).await;
    let s1 = settle(fx, &r, stated(100_000)).await.must();
    assert_eq!(
        s1,
        Settlement::Closed {
            held: usd(250_000),
            charged: Charged::Amount(usd(100_000))
        }
    );
    let a1 = counted_day(fx, p).await;
    assert_eq!(a1.counted.at_most(), usd(100_000));
    // v1 applied `actual - held` on every call: a second settle must move nothing.
    let s2 = settle(fx, &r, stated(100_000)).await.must();
    assert_eq!(
        s2,
        Settlement::AlreadyClosed {
            charged: Charged::Amount(usd(100_000))
        }
    );
    assert_eq!(counted_day(fx, p).await, a1);
}

pub(super) async fn c02(fx: &Fixture) {
    let (p, route) = day_payer(fx, 1_000_000).await;
    let r = admit(fx, &route, 250_000).await;
    settle(fx, &r, stated(100_000)).await.must();
    let before = counted_day(fx, p).await;
    let e = settle(fx, &r, stated(200_000)).await.must_err();
    assert!(matches!(e, SettleError::Conflict { .. }), "{e:?}");
    assert_eq!(
        counted_day(fx, p).await,
        before,
        "nothing moves on a conflict"
    );
    // Stated after Voided is a conflict as well.
    let v = admit(fx, &route, 100_000).await;
    assert!(matches!(
        fx.engine.void(v.id, v.hold, &route, v.proof()).await.must(),
        Voided::Released { .. }
    ));
    let e = settle(fx, &v, stated(5)).await.must_err();
    assert!(matches!(e, SettleError::Conflict { .. }), "{e:?}");
    assert_eq!(charge(fx, v.id).await, Charge::Voided);
}

/// The ended and listed of a row, read back through a replay at the engine.
async fn replay_of(fx: &Fixture, route: &Route, r: &Res) -> crate::engine::Replay {
    let (_a, got) = reserve_raw(fx, route, r.id, r.hold).await;
    match got.must() {
        Reserve::Replayed(rep) => rep,
        other => panic!("expected a replay, got {other:?}"),
    }
}

pub(super) async fn c03(fx: &Fixture) {
    let (p, route) = day_payer(fx, 10_000_000).await;

    // open + Stated: Received is `stated`, Unreceived is `unclaimed`, free is zero in both.
    let a = admit(fx, &route, 500).await;
    settle(fx, &a, stated(300)).await.must();
    assert_eq!(charge(fx, a.id).await, Charge::Stated(usd(300)));
    let b = admit(fx, &route, 500).await;
    settle(
        fx,
        &b,
        stated_as(300, Delivery::Unreceived, Returned::Ok, false),
    )
    .await
    .must();
    assert_eq!(charge(fx, b.id).await, Charge::Unclaimed(usd(300)));
    let free_rx = admit(fx, &route, 500).await;
    settle(fx, &free_rx, stated(0)).await.must();
    assert_eq!(charge(fx, free_rx.id).await, Charge::Stated(Usd::ZERO));
    let free_dropped = admit(fx, &route, 500).await;
    settle(
        fx,
        &free_dropped,
        stated_as(0, Delivery::Unreceived, Returned::Ok, false),
    )
    .await
    .must();
    assert_eq!(
        charge(fx, free_dropped.id).await,
        Charge::Unclaimed(Usd::ZERO)
    );

    // Stated + same cost and returned, another listed: AlreadyClosed, the first listed stands.
    let c = admit(fx, &route, 500).await;
    settle(
        fx,
        &c,
        stated_as(300, Delivery::Received, Returned::Ok, true),
    )
    .await
    .must();
    let again = settle(
        fx,
        &c,
        stated_as(300, Delivery::Unreceived, Returned::Ok, false),
    )
    .await
    .must();
    assert_eq!(again, Settlement::AlreadyClosed {
            charged: Charged::Amount(usd(300))
        });
    assert_eq!(
        charge(fx, c.id).await,
        Charge::Stated(usd(300)),
        "the first delivery stands"
    );
    // Same cost, another `returned`: a conflict; another cost: a conflict.
    let e = settle(
        fx,
        &c,
        stated_as(300, Delivery::Received, Returned::Err, true),
    )
    .await
    .must_err();
    assert!(matches!(e, SettleError::Conflict { .. }));
    // Stated + Unknown: the fact stands.
    assert_eq!(
        settle(fx, &c, unknown(Some(Returned::Ok))).await.must(),
        Settlement::AlreadyClosed {
            charged: Charged::Amount(usd(300))
        }
    );

    // Unknown + Unknown: AlreadyClosed, the first `ended` stands.
    let d = admit(fx, &route, 500).await;
    assert_eq!(
        settle(fx, &d, unknown(None)).await.must(),
        Settlement::Closed {
            held: usd(500),
            charged: Charged::Unknown
        }
    );
    assert_eq!(replay_of(fx, &route, &d).await.ended, Some(Ended::Lost));
    assert_eq!(
        settle(fx, &d, unknown(Some(Returned::Ok))).await.must(),
        Settlement::AlreadyClosed {
            charged: Charged::Unknown
        }
    );
    assert_eq!(replay_of(fx, &route, &d).await.ended, Some(Ended::Lost));
    // Unknown + Stated: Corrected; counters move by m - held; a lost row's ended becomes the
    // settle's returned; the row lands Stated or Unclaimed by the late settle's delivery.
    let before = counted_day(fx, p).await;
    let late = settle(
        fx,
        &d,
        stated_as(200, Delivery::Unreceived, Returned::Err, true),
    )
    .await
    .must();
    assert_eq!(
        late,
        Settlement::Corrected {
            was_unknown_at: usd(500),
            charged: usd(200)
        }
    );
    let after = counted_day(fx, p).await;
    assert_eq!(after.counted.at_most().micro_usd(), before.counted.at_most().micro_usd() - 300);
    assert_eq!(
        after.unconfirmed.micro_usd(),
        before.unconfirmed.micro_usd() - 500
    );
    assert_eq!(charge(fx, d.id).await, Charge::Unclaimed(usd(200)));
    assert_eq!(
        replay_of(fx, &route, &d).await.ended,
        Some(Ended::Returned(Returned::Err))
    );
    // ... and a late FREE releases the whole hold.
    let e2 = admit(fx, &route, 400).await;
    settle(fx, &e2, unknown(Some(Returned::Ok))).await.must();
    let late_free = settle(fx, &e2, stated(0)).await.must();
    assert_eq!(
        late_free,
        Settlement::Corrected {
            was_unknown_at: usd(400),
            charged: Usd::ZERO
        }
    );
    assert_eq!(charge(fx, e2.id).await, Charge::Stated(Usd::ZERO));
    // A late unknown on a corrected row is AlreadyClosed.
    assert!(matches!(
        settle(fx, &e2, unknown(None)).await.must(),
        Settlement::AlreadyClosed { .. }
    ));

    // Voided + Unknown: AlreadyClosed.
    let v = admit(fx, &route, 100).await;
    fx.engine.void(v.id, v.hold, &route, v.proof()).await.must();
    assert_eq!(
        settle(fx, &v, unknown(None)).await.must(),
        Settlement::AlreadyClosed {
            charged: Charged::Amount(Usd::ZERO)
        }
    );
    // listed counts, and only the first listed counts.
    let b = fx
        .ledger
        .spend(Scope::PayerDay {
            payer: p.into(),
            day: today(fx),
        })
        .await
        .must();
    assert_eq!(
        b.parts().listed_calls,
        2,
        "c (first listed wins) and d (late listed)"
    );
    assert_eq!(
        b.parts().reservations,
        b.parts().stated_calls
            + b.parts().unclaimed_calls
            + b.parts().free_calls
            + b.parts().unknown_calls
            + b.parts().held_calls
            + b.parts().replayed_calls
            + b.parts().voided_calls
    );
    assert_eq!(
        fx.ledger
            .audit(Scope::PayerDay {
                payer: p.into(),
                day: today(fx)
            })
            .await
            .must(),
        vec![]
    );
}

pub(super) async fn c04(fx: &Fixture) {
    // Zero has one source. stated(ZERO) is unknown() in every carrier.
    assert_eq!(CallCost::stated(Usd::ZERO), CallCost::unknown());
    assert_eq!(FailCost::stated(Usd::ZERO), FailCost::unknown());
    assert_ne!(CallCost::free(), CallCost::unknown());
    assert_eq!(
        crate::cost::MeteredErr::cost(&crate::cost::MeteredFailure::new((), crate::cost::FailCost::stated(Usd::ZERO))),
        FailCost::unknown()
    );
    assert_eq!(
        crate::cost::Metered::cost(&crate::cost::MeteredReply::new((), crate::cost::CallCost::stated(Usd::ZERO))),
        CallCost::unknown()
    );
    assert_ne!(CallCost::stated(usd(5)), CallCost::unknown());

    let p = fx.ambient_payer(DayCap::Limited(usd(1_000_000))).await;
    let spend = fx.ambient_spend(p, crate::config::CancelCheck::never());
    let n = count();
    // An Unknown call stays counted at its hold; a reply with no stated cost is the same.
    let b = spend
        .pay(price(500), ok_with(CallCost::unknown(), &n))
        .await
        .must();
    assert_eq!(
        charge(fx, b.paid_ref.id()).await,
        Charge::Unknown { bound: hold(500) }
    );
    // ONLY free() settles zero and releases the hold; every free row is countable.
    for _ in 0..3 {
        spend
            .pay(price(500), ok_with(CallCost::free(), &n))
            .await
            .must();
    }
    // A stated cost above zero settles Stated.
    let s = spend
        .pay(price(500), ok_with(CallCost::stated(usd(7)), &n))
        .await
        .must();
    assert_eq!(charge(fx, s.paid_ref.id()).await, Charge::Stated(usd(7)));
    fx.flush().await;
    let t = fx.ledger.today(p.into()).await.must();
    assert_eq!(t.buckets.parts().free_calls, 3);
    assert_eq!(t.buckets.parts().stated_calls, 1);
    // The unknown row keeps counting: counted = unknown bound + stated.
    assert_eq!(counted_day(fx, p).await.counted.at_most(), usd(507));
    assert!(!t.buckets.sum().is_confirmed());
    // A zero error cost that is not free() is unknown too.
    let e = spend
        .pay_once(
            new_key(),
            price(500),
            err_with(FailCost::stated(Usd::ZERO), &n),
        )
        .await
        .must_err();
    let PayError::Call { paid_ref, .. } = e else {
        panic!("expected a Call error")
    };
    assert_eq!(
        charge(fx, paid_ref.id()).await,
        Charge::Unknown { bound: hold(500) }
    );
}

pub(super) async fn c07(fx: &Fixture) {
    // A meter route: a stated settle over its hold trips Overrun and stops that meter.
    let unit = fx.unit(usd(10_000_000), usd(10_000_000)).await;
    let route = unit.route();
    let a = admit(fx, &route, 1_000).await;
    let in_flight = admit(fx, &route, 1_000).await;
    settle(
        fx,
        &a,
        stated_as(5_000, Delivery::Received, Returned::Ok, false),
    )
    .await
    .must();
    let alw = fx
        .ledger
        .admission_at(Counted::Allowance(unit.allowance()))
        .await
        .must();
    let met = fx
        .ledger
        .admission_at(Counted::Meter(unit.meter()))
        .await
        .must();
    // counted = the stated 5_000 plus the other hold of 1_000: allowance and meter rose by the
    // EXCESS (4_000) over the hold, not by the full charge.
    assert_eq!(alw.counted.at_most(), usd(6_000));
    assert_eq!(met.counted.at_most(), usd(6_000));
    let rec = fx
        .ledger
        .overrun_at(unit.meter())
        .await
        .must()
        .must_with("overrun recorded");
    assert_eq!(rec.excess, usd(4_000));
    assert_eq!(rec.kind, crate::usd::HoldKind::Flat);
    // The next reserve on that meter is Limit::Overrun, with the meter's fill.
    let (_a, got) = reserve_raw(fx, &route, new_key(), hold(1)).await;
    match got.must() {
        Reserve::Exhausted(e) => {
            assert_eq!(e.limit, Limit::Overrun);
            assert_eq!(e.cap, usd(10_000_000));
            assert_eq!(e.asked, usd(1));
        }
        other => panic!("expected Overrun, got {other:?}"),
    }
    // The in-flight settle still lands; a sibling meter under the allowance still admits.
    settle(fx, &in_flight, stated(900)).await.must();
    let (_sibling_key, sibling) = fx.another_attempt(&unit).await;
    admit(fx, &Route::Cap(sibling), 100).await;
    let parts = fx
        .ledger
        .spend_at(Counted::Meter(unit.meter()))
        .await
        .must()
        .parts();
    assert_eq!(parts.overrun, usd(4_000));
    let t = fx.ledger.today(unit.payer.into()).await.must();
    assert_eq!(t.overrun_meters, 1);

    // An under-stated hold on the ambient route: payer-day spent rises by the excess, the record
    // goes to ambient_overrun, and the route is never suspended (the day cap is the brake).
    let p = fx.ambient_payer(DayCap::Limited(usd(1_000_000))).await;
    let amb = Route::Ambient(p);
    let h = admit(fx, &amb, 1).await;
    settle(fx, &h, stated(1_000)).await.must();
    let t = fx.ledger.today(p.into()).await.must();
    assert_eq!(t.ambient_overrun, usd(999));
    assert_eq!(counted_day(fx, p).await.counted.at_most(), usd(1_000));
    admit(fx, &amb, 10).await;
}

pub(super) async fn c08(fx: &Fixture) {
    let unit = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let route = unit.route();
    let mut rs = Vec::new();
    for i in 0..6 {
        let r = admit(fx, &route, 1_000 + i).await;
        rs.push(r);
    }
    let before = fx
        .ledger
        .admission_at(Counted::Meter(unit.meter()))
        .await
        .must();
    for r in &rs {
        settle(fx, r, unknown(None)).await.must();
    }
    let after = fx
        .ledger
        .admission_at(Counted::Meter(unit.meter()))
        .await
        .must();
    assert_eq!(
        before, after,
        "an Unknown close never moves a counter (Rule U)"
    );
    assert_eq!(
        after.unconfirmed, after.counted.at_most(),
        "unknown holds stay unconfirmed"
    );
    // A later Stated corrects the difference.
    let [first, ..] = rs.as_slice() else {
        panic!("six holds were admitted")
    };
    settle(fx, first, stated(10)).await.must();
    let corrected = fx
        .ledger
        .admission_at(Counted::Meter(unit.meter()))
        .await
        .must();
    assert_eq!(
        corrected.counted.at_most().micro_usd(),
        after.counted.at_most().micro_usd() - 1_000 + 10
    );
}

pub(super) async fn c14(fx: &Fixture) {
    let (p, route) = day_payer(fx, 1_000_000).await;
    // A hold voided by its own attempt: Voided, counters released in full.
    let r = admit(fx, &route, 400).await;
    assert_eq!(counted_day(fx, p).await.counted.at_most(), usd(400));
    assert_eq!(
        fx.engine.void(r.id, r.hold, &route, r.proof()).await.must(),
        Voided::Released { held: usd(400) }
    );
    assert_eq!(counted_day(fx, p).await.counted.at_most(), Usd::ZERO);
    assert_eq!(charge(fx, r.id).await, Charge::Voided);
    // A second void is AlreadyClosed.
    assert_eq!(
        fx.engine.void(r.id, r.hold, &route, r.proof()).await.must(),
        Voided::AlreadyClosed
    );

    // A void with no row writes a tombstone: a later reserve of that id replays Voided, counts
    // nothing, and there is still one row.
    let id = new_key();
    let attempt = crate::engine::Attempt::new();
    let proof = crate::engine::NotSent::by_attempt(&attempt);
    assert_eq!(
        fx.engine.void(id, hold(300), &route, proof).await.must(),
        Voided::Tombstoned
    );
    let (_a, got) = reserve_raw(fx, &route, id, hold(999)).await;
    match got.must() {
        Reserve::Replayed(rep) => assert_eq!(rep.charge, Charge::Voided),
        other => panic!("a late reserve must replay Voided, got {other:?}"),
    }
    assert_eq!(counted_day(fx, p).await.counted.at_most(), Usd::ZERO);
    let rows = fx
        .ledger
        .spend(Scope::PayerDay {
            payer: p.into(),
            day: today(fx),
        })
        .await
        .must();
    assert_eq!(rows.parts().reservations, 2);

    // A void never overwrites evidence: Stated, Unclaimed, Unknown rows are AlreadyClosed.
    let s = admit(fx, &route, 100).await;
    settle(fx, &s, stated(50)).await.must();
    assert_eq!(
        fx.engine.void(s.id, s.hold, &route, s.proof()).await.must(),
        Voided::AlreadyClosed
    );
    assert_eq!(charge(fx, s.id).await, Charge::Stated(usd(50)));
    let u = admit(fx, &route, 100).await;
    settle(fx, &u, unknown(None)).await.must();
    assert_eq!(
        fx.engine.void(u.id, u.hold, &route, u.proof()).await.must(),
        Voided::AlreadyClosed
    );
    assert_eq!(charge(fx, u.id).await, Charge::Unknown { bound: hold(100) });

    // The attempt guard: a void by another attempt of an OPEN row is NotYours, untouched.
    let o = admit(fx, &route, 100).await;
    let other = crate::engine::Attempt::new();
    let before = counted_day(fx, p).await;
    assert_eq!(
        fx.engine
            .void(
                o.id,
                o.hold,
                &route,
                crate::engine::NotSent::by_attempt(&other)
            )
            .await
            .must(),
        Voided::NotYours
    );
    assert_eq!(counted_day(fx, p).await, before);
    assert!(matches!(charge(fx, o.id).await, Charge::Held(_)));
}

pub(super) async fn c15(fx: &Fixture) {
    use chrono::TimeZone;
    let (p, route) = day_payer(fx, 1_000_000).await;
    let late = chrono::Utc
        .with_ymd_and_hms(2026, 1, 1, 23, 59, 59)
        .single()
        .must();
    let day1 = crate::ids::Day::of(late);
    // Move the clock to 23:59:59 of day 1.
    let now = fx.clock.now();
    fx.clock.advance((late - now).to_std().must());
    let r = admit(fx, &route, 500).await;
    let swept = admit(fx, &route, 300).await;
    fx.clock.advance(std::time::Duration::from_secs(2));
    let day2 = crate::ids::Day::of(fx.clock.now());
    assert_ne!(day1, day2);
    // Settled after midnight: it bills the day of its reserve.
    settle(fx, &r, stated(200)).await.must();
    let on = |d| Scope::PayerDay {
        payer: p.into(),
        day: d,
    };
    assert_eq!(
        fx.ledger.admission(on(day1)).await.must().counted.at_most(),
        usd(200 + 300)
    );
    assert_eq!(
        fx.ledger.admission(on(day2)).await.must().counted.at_most(),
        Usd::ZERO
    );
    // A sweep close the next day also changes nothing on either row (Rule U) and its late
    // correction still bills the reserve's day.
    fx.clock.advance(std::time::Duration::from_secs(3600));
    let floor = std::time::Duration::from_secs(1);
    let batch = nz(100);
    let swept_n = fx
        .ledger
        .close_abandoned(crate::reads::Abandon::Ambient, floor, batch)
        .await
        .must();
    assert!(swept_n.closed >= 1);
    assert_eq!(fx.ledger.admission(on(day1)).await.must().counted.at_most(), usd(500));
    settle(
        fx,
        &swept,
        stated_as(1_000, Delivery::Received, Returned::Ok, false),
    )
    .await
    .must();
    // the excess over the hold (700) is booked on the day of the RESERVE
    assert_eq!(
        fx.ledger.admission(on(day1)).await.must().counted.at_most(),
        usd(200 + 1_000)
    );
    assert_eq!(
        fx.ledger.admission(on(day2)).await.must().counted.at_most(),
        Usd::ZERO
    );
    let t = fx.ledger.today(p.into()).await.must();
    assert_eq!(t.day, day2);
    assert_eq!(t.buckets.parts().reservations, 0, "the new day starts at zero");
    assert_eq!(
        t.resets_at,
        chrono::Utc
            .with_ymd_and_hms(2026, 1, 3, 0, 0, 0)
            .single()
            .must()
    );
}

pub(super) async fn c25(fx: &Fixture) {
    let ghost = Ticket {
        paid_ref: PaidRef::new(new_key()),
    };
    let e = fx.engine.settle(&ghost, stated(1)).await.must_err();
    assert!(
        matches!(e, SettleError::UnknownReservation(id) if id == ghost.paid_ref.id()),
        "{e:?}"
    );
}
