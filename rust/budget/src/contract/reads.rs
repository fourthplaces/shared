//! C13, C17, C18, C24, C81: replay rows, cost_of, spend and its sums, reads on a dead ledger, the
//! room of an allowance.

use crate::cost::CallCost;
use crate::engine::{Delivery, Engine, Returned, Route};
use crate::errors::{LedgerFault, Misuse, PayError, ReadError, ReplayError, Stopped};
use crate::fakes::{Op, Script};
use crate::ids::{AllowanceKey, AmbientPayer, AnyPayer, Cap, DayCap, IdemKey, ReservationId, WorkKey};
use crate::engine::Reserve;
use crate::errors::{Exhausted, Limit};
use crate::reads::{Charge, Counted, DayReads, Reads, Remaining, ReplayTo, Scope};
use crate::usd::Usd;
use crate::Sum;

use super::fixture::{Fixture, Kind};
use super::kit::*;

pub(super) async fn c13(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Limited(usd(1_000_000))).await;
    let id = new_key();
    let before = counted_day(fx, p).await;
    let pr = fx
        .ledger
        .record_replay(crate::ids::ReplayId::of_reservation(id), ReplayTo::Ambient(p), usd(777))
        .await
        .must();
    // counters unchanged; replayed shows apart; the sum excludes it
    assert_eq!(counted_day(fx, p).await, before);
    let b = fx
        .ledger
        .spend(Scope::PayerDay {
            payer: p.into(),
            day: today(fx),
        })
        .await
        .must();
    assert_eq!(b.parts().replayed, usd(777));
    assert_eq!(b.parts().replayed_calls, 1);
    assert_eq!(
        b.sum(),
        Sum::Final {
            total: Usd::ZERO,
            listed: Usd::ZERO
        }
    );
    assert_eq!(charge(fx, id).await, Charge::Replayed(usd(777)));
    // same id and amount: the same PaidRef; another amount is OtherAmount, a real reservation id is
    // IsRealCall: each refusal says only what the ledger holds
    assert_eq!(
        fx.ledger
            .record_replay(crate::ids::ReplayId::of_reservation(id), ReplayTo::Ambient(p), usd(777))
            .await
            .must(),
        pr
    );
    assert!(matches!(
        fx.ledger.record_replay(crate::ids::ReplayId::of_reservation(id), ReplayTo::Ambient(p), usd(1)).await,
        Err(ReplayError::OtherAmount { recorded, attempted, .. }) if recorded == usd(777) && attempted == usd(1)
    ));
    let real = admit(fx, &Route::Ambient(p), 100).await;
    assert!(matches!(
        fx.ledger
            .record_replay(crate::ids::ReplayId::of_reservation(real.id), ReplayTo::Ambient(p), usd(100))
            .await,
        Err(ReplayError::IsRealCall { reservation }) if reservation.uuid() == real.id.uuid()
    ));
    // the same id and the same amount from ANOTHER owner is neither an amount nor a real call:
    // identity comes first (Rule I), so it says OtherOwner and nothing about the other owner's row
    let stranger_payer = fx.ambient_payer(DayCap::Unmetered).await;
    assert!(matches!(
        fx.ledger
            .record_replay(crate::ids::ReplayId::of_reservation(id), ReplayTo::Ambient(stranger_payer), usd(777))
            .await,
        Err(ReplayError::OtherOwner { reservation }) if reservation.uuid() == id.uuid()
    ));
    // pay_once on a replay row's id from the same owner is KeyIsReplay, closure never invoked;
    // from another owner it is KeyOwnedElsewhere.
    let n = count();
    let e = fx
        .ambient_spend(p, crate::config::CancelCheck::never())
        .pay_once(id, price(10), eff_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(
        matches!(e, PayError::Stopped(Stopped::Misuse(Misuse::KeyIsReplay { key })) if key == id.uuid()),
        "{e:?}"
    );
    let q = fx.ambient_payer(DayCap::Unmetered).await;
    let e = fx
        .ambient_spend(q, crate::config::CancelCheck::never())
        .pay_once(id, price(10), eff_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(
        matches!(
            e,
            PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { .. }))
        ),
        "{e:?}"
    );
    // A replay recorded on a cap is owned by (payer, allowance): ANOTHER attempt of that allowance
    // meets a replay, a cap of another allowance meets a stranger's key.
    let u = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let rid = new_key();
    fx.ledger
        .record_replay(crate::ids::ReplayId::of_reservation(rid), ReplayTo::Cap(u.key), usd(5))
        .await
        .must();
    let (_key, again) = fx.another_attempt(&u).await;
    let e = fx
        .cap_spend(again)
        .pay_once(rid, price(10), eff_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(
        matches!(e, PayError::Stopped(Stopped::Misuse(Misuse::KeyIsReplay { key })) if key == rid.uuid()),
        "{e:?}"
    );
    let stranger = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let e = fx
        .unit_spend(&stranger)
        .pay_once(rid, price(10), eff_with(CallCost::free(), &n))
        .await
        .must_err();
    assert!(
        matches!(
            e,
            PayError::Stopped(Stopped::Misuse(Misuse::KeyOwnedElsewhere { .. }))
        ),
        "{e:?}"
    );
    assert_eq!(seen(&n), 0);
    // a replay on an unknown meter / payer is typed
    let ghost = WorkKey::from_test_name("ghost");
    assert_eq!(
        fx.ledger
            .record_replay(crate::ids::ReplayId::of_reservation(new_key()), ReplayTo::Cap(ghost), usd(1))
            .await,
        Err(ReplayError::UnknownCap(ghost))
    );
}

pub(super) async fn c17(fx: &Fixture) {
    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let amb = Route::Ambient(p);
    let open = admit(fx, &amb, 100).await;
    let done = admit(fx, &amb, 200).await;
    settle(fx, &done, stated(50)).await.must();
    let never = new_key();
    let ids = [done.id, never, open.id, done.id];
    let got = fx.ledger.cost_of(&ids).await.must();
    assert_eq!(got.len(), 4);
    let [d1, n1, o1, d2] = got.as_slice() else {
        panic!("four ids in, four costs out, in the order asked")
    };
    assert_eq!(*d1, Some(Charge::Stated(usd(50))));
    assert_eq!(*n1, None);
    assert_eq!(*o1, Some(Charge::Held(usd(100))));
    assert_eq!(d2, d1, "duplicates are repeated");
    assert_eq!(fx.ledger.cost_of(&[]).await.must(), vec![]);
    // 100k ids complete (chunked): a missing id is never dropped or zeroed. Only Postgres chunks its
    // parameters; the fake has nothing to prove past a thousand.
    let big: usize = match fx.kind() {
        super::fixture::Kind::Fake => 1_000,
        super::fixture::Kind::Pg => 100_000,
    };
    let n_ids = big;
    let many: Vec<ReservationId> = (0..n_ids)
        .map(|i| match i {
            0 => open.id,
            i if i == n_ids - 1 => done.id,
            _ => new_key(),
        })
        .collect();
    let got = fx.ledger.cost_of(&many).await.must();
    assert_eq!(got.len(), n_ids);
    for (i, c) in got.iter().enumerate() {
        let expected = match i {
            0 => Some(Charge::Held(usd(100))),
            i if i == n_ids - 1 => Some(Charge::Stated(usd(50))),
            _ => None,
        };
        assert_eq!(*c, expected, "id {i}: the answer is in the order asked");
    }
}

pub(super) async fn c18(fx: &Fixture) {
    // Zero reservations on an existing entity: honest zeros, and the sum is Final{0, 0}.
    let unit = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let m = unit.meter();
    let route = unit.route();
    let zero = Sum::Final {
        total: Usd::ZERO,
        listed: Usd::ZERO,
    };
    assert_eq!(
        fx.ledger.spend_at(Counted::Meter(m)).await.must().sum(),
        zero
    );
    assert_eq!(
        fx.ledger
            .spend_at(Counted::Allowance(unit.allowance()))
            .await
            .must()
            .sum(),
        zero
    );
    let adm = fx.ledger.admission_at(Counted::Meter(m)).await.must();
    assert_eq!((adm.counted.at_most(), adm.unconfirmed), (Usd::ZERO, Usd::ZERO));
    let t = fx.ledger.today(unit.payer.into()).await.must();
    assert_eq!(t.buckets.sum(), zero);
    assert_eq!(t.buckets.parts().reservations, 0);

    // One of every charge: held, unknown, stated, unclaimed, free (both), listed, voided, replayed.
    let held = admit(fx, &route, 1_000).await;
    let unk = admit(fx, &route, 2_000).await;
    settle(fx, &unk, unknown(None)).await.must();
    let st = admit(fx, &route, 500).await;
    settle(fx, &st, stated(300)).await.must();
    let un = admit(fx, &route, 500).await;
    settle(
        fx,
        &un,
        stated_as(200, Delivery::Unreceived, Returned::Ok, false),
    )
    .await
    .must();
    let fr = admit(fx, &route, 500).await;
    settle(fx, &fr, stated(0)).await.must();
    let fr2 = admit(fx, &route, 500).await;
    settle(
        fx,
        &fr2,
        stated_as(0, Delivery::Unreceived, Returned::Ok, false),
    )
    .await
    .must();
    let li = admit(fx, &route, 500).await;
    settle(
        fx,
        &li,
        stated_as(400, Delivery::Received, Returned::Ok, true),
    )
    .await
    .must();
    let vo = admit(fx, &route, 500).await;
    fx.engine
        .void(vo.id, vo.hold, &route, vo.proof())
        .await
        .must();
    fx.ledger
        .record_replay(crate::ids::ReplayId::of_reservation(new_key()), ReplayTo::Cap(unit.key), usd(9_999))
        .await
        .must();

    let b = fx.ledger.spend_at(Counted::Meter(m)).await.must();
    let p = b.parts();
    assert_eq!(
        (p.stated, p.stated_calls),
        (usd(700), 2),
        "stated and listed are stated money"
    );
    assert_eq!((p.unclaimed, p.unclaimed_calls), (usd(200), 1));
    assert_eq!(p.free_calls, 2, "a free row is in free_calls only");
    assert_eq!(
        (p.unknown_bound, p.unknown_calls, p.unknown_lost_calls),
        (usd(2_000), 1, 1)
    );
    assert_eq!((p.held, p.held_calls), (usd(1_000), 1));
    assert_eq!(
        (p.replayed, p.replayed_calls, p.voided_calls),
        (usd(9_999), 1, 1)
    );
    assert_eq!((p.listed_calls, p.listed), (1, usd(400)));
    assert_eq!(
        p.reservations,
        p.stated_calls
            + p.unclaimed_calls
            + p.free_calls
            + p.unknown_calls
            + p.held_calls
            + p.replayed_calls
            + p.voided_calls,
        "listed_calls is an overlay, not a bucket"
    );
    // The sum: Open, with floor <= ceiling == floor + unknown + held, replayed and voided in none.
    match b.sum() {
        Sum::Open {
            floor,
            ceiling,
            listed,
            open_calls,
            unknown_calls,
        } => {
            assert_eq!(floor.at_least(), usd(900));
            assert_eq!(ceiling.at_most(), usd(900 + 2_000 + 1_000));
            assert_eq!((listed, open_calls, unknown_calls), (usd(400), 1, 1));
            assert_eq!(open_calls, p.held_calls);
        }
        other => panic!("expected Open, got {other:?}"),
    }
    assert_eq!(b.sum().bounds_usd(), (usd(900), usd(3_900)));
    assert_eq!(b.sum().listed(), usd(400));
    assert!(!b.sum().is_confirmed());
    // admission.counted.at_most() equals the Open ceiling; unconfirmed is open + unknown holds
    let adm = fx.ledger.admission_at(Counted::Meter(m)).await.must();
    assert_eq!((adm.counted.at_most(), adm.unconfirmed), (usd(3_900), usd(3_000)));

    // Close everything that was open: Final, with the listed part inside the total.
    settle(fx, &held, stated(1_000)).await.must();
    settle(fx, &unk, stated(2_000)).await.must();
    let fin = fx.ledger.spend_at(Counted::Meter(m)).await.must().sum();
    assert_eq!(
        fin,
        Sum::Final {
            total: usd(3_900),
            listed: usd(400)
        }
    );
    assert_eq!(fin.bounds_usd(), (usd(3_900), usd(3_900)));
    assert!(!fin.is_confirmed(), "a listed part means not confirmed");
    assert_eq!(
        fx.ledger
            .admission_at(Counted::Meter(m))
            .await
            .must()
            .counted.at_most(),
        usd(3_900)
    );

    // An unknown call that returned with an error (`ended = 'err'`) counts in `unknown_calls`
    // and `unknown_bound`, never in `unknown_lost_calls` (which tracks only `ended = 'lost'`).
    let unk_err = admit(fx, &route, 600).await;
    settle(fx, &unk_err, unknown(Some(Returned::Err))).await.must();
    let after_err = fx.ledger.spend_at(Counted::Meter(m)).await.must().parts();
    assert_eq!(
        (after_err.unknown_bound, after_err.unknown_calls, after_err.unknown_lost_calls),
        (usd(600), 1, 0)
    );

    // Unopened ids: the matching *NotOpen; spend fails; spend_each tolerates (None is not a zero).
    let ghost = WorkKey::from_test_name("ghost");
    assert_eq!(
        fx.ledger.spend(Scope::Cap(ghost)).await,
        Err(ReadError::CapNotOpen(ghost))
    );
    let each = fx.ledger.spend_each(&[ghost, unit.key, ghost]).await.must();
    assert_eq!(
        each.iter().map(|(k, _)| *k).collect::<Vec<_>>(),
        vec![ghost, unit.key, ghost]
    );
    let [(_, gone), (_, here), _] = each.as_slice() else {
        panic!("three ids in, three reads out")
    };
    assert_eq!(*gone, None);
    assert!(here.is_some());
    let gp = AmbientPayer::named("ghost payer");
    assert!(matches!(
        fx.ledger.today(gp.into()).await,
        Err(ReadError::UnknownPayer(_))
    ));
    assert!(matches!(
        fx.ledger
            .admission(Scope::Allowance(AllowanceKey::named("nope")))
            .await,
        Err(ReadError::AllowanceNotOpen(_))
    ));

    // Scope::PayerDay covers meter-route rows.
    let day = fx
        .ledger
        .spend(Scope::PayerDay {
            payer: unit.payer.into(),
            day: today(fx),
        })
        .await
        .must();
    assert_eq!(
        day.parts().stated_calls,
        4,
        "stated, listed and the two corrected rows"
    );

    // Cap(key) is the root cap AND every nested cap under it, each row once; a cap's counters
    // (admission, audit) cover its whole family.
    let main_only = fx.ledger.spend_at(Counted::Meter(m)).await.must();
    let main_counted = fx
        .ledger
        .admission_at(Counted::Meter(m))
        .await
        .must()
        .counted.at_most();
    let sub = fx.engine.open_nested(m, usd(10_000), None).await.must();
    let n = count();
    fx.cap_spend(sub)
        .pay(price(100), ok_with(CallCost::stated(usd(70)), &n))
        .await
        .must();
    fx.flush().await;
    let family = fx.ledger.spend(Scope::Cap(unit.key)).await.must();
    assert_eq!(
        family.sum().bounds_usd().0.micro_usd(),
        main_only.sum().bounds_usd().0.micro_usd() + 70
    );
    assert_eq!(
        family.parts().reservations,
        main_only.parts().reservations + 1
    );
    let sub_only = fx.ledger.spend_at(Counted::Meter(sub)).await.must();
    assert_eq!(sub_only.sum().bounds_usd().0, usd(70));
    assert_eq!(sub_only.parts().reservations, 1);
    // a meter, read any way, is its FAMILY: the root's figure never silently leaves its nested
    // caps out (misuse: a root's `spend_each` read as the cap's total)
    assert_eq!(
        fx.ledger.spend_at(Counted::Meter(m)).await.must(),
        family,
        "a root meter is its family, nested caps included"
    );
    assert_eq!(
        fx.ledger
            .admission_at(Counted::Meter(m))
            .await
            .must()
            .counted.at_most()
            .micro_usd(),
        main_counted.micro_usd() + 70,
        "the root's counter covers its family"
    );
    assert_eq!(
        fx.ledger
            .admission_at(Counted::Meter(sub))
            .await
            .must()
            .counted.at_most(),
        usd(70)
    );
    for of in [Counted::Meter(m), Counted::Meter(sub)] {
        assert_eq!(fx.ledger.audit_at(of).await.must(), vec![], "{of:?}");
    }
    let each = fx.ledger.spend_each(&[unit.key]).await.must();
    let [(_, Some(b))] = each.as_slice() else {
        panic!("one open cap in, one read out")
    };
    assert_eq!(
        *b, family,
        "spend_each of a root is its family, the same figure as `Cap`"
    );

    // remaining(): Unlimited, Left, counted == cap is Left(0), Over after a lowered cap.
    let ap = fx.ambient_payer(DayCap::Limited(usd(1_000))).await;
    let t = fx.ledger.today(ap.into()).await.must();
    assert_eq!(t.remaining(), Remaining::Left(usd(1_000)));
    let r = admit(fx, &Route::Ambient(ap), 1_000).await;
    assert_eq!(
        fx.ledger.today(ap.into()).await.must().remaining(),
        Remaining::Left(Usd::ZERO)
    );
    fx.ledger
        .set_day_cap(ap.into(), DayCap::Limited(usd(400)))
        .await
        .must();
    assert_eq!(
        fx.ledger.today(ap.into()).await.must().remaining(),
        Remaining::Over(usd(600))
    );
    fx.ledger
        .set_day_cap(ap.into(), DayCap::Unmetered)
        .await
        .must();
    assert_eq!(
        fx.ledger.today(ap.into()).await.must().remaining(),
        Remaining::Unlimited
    );
    let _ = r;
}

pub(super) async fn c24(fx: &Fixture) {
    // A dead ledger answers every read with a fault, never an Ok zero.
    let ids = [new_key()];
    let key = WorkKey::from_test_name("m");
    let p: AnyPayer = AmbientPayer::named("p").into();
    let day = today(fx);
    let a = AllowanceKey::named("a");
    match fx.kind() {
        Kind::Fake => {
            let open = fx.unit(usd(10), usd(10)).await;
            for op in [
                Op::Spend,
                Op::SpendEach,
                Op::Admission,
                Op::Room,
                Op::Today,
                Op::Overrun,
                Op::Audit,
                Op::CostOf,
            ] {
                fx.st.push(Script::FailNext {
                    op,
                    fault: LedgerFault::Unavailable,
                });
                let faulted = match op {
                    Op::Spend => fx.ledger.spend(Scope::Allowance(a)).await.is_err(),
                    Op::SpendEach => fx.ledger.spend_each(&[key]).await.is_err(),
                    Op::Admission => fx.ledger.admission(Scope::Cap(key)).await.is_err(),
                    // An OPEN allowance, so only the scripted fault can make this an error.
                    Op::Room => matches!(
                        fx.ledger.room(&open.akey).await,
                        Err(ReadError::Ledger(LedgerFault::Unavailable))
                    ),
                    Op::Today => fx.ledger.today(p).await.is_err(),
                    Op::Overrun => fx.ledger.overrun(&key).await.is_err(),
                    Op::Audit => fx
                        .ledger
                        .audit(Scope::PayerDay { payer: p, day })
                        .await
                        .is_err(),
                    _ => fx.ledger.cost_of(&ids).await.is_err(),
                };
                assert!(faulted, "{op:?} must fault, never read zero");
            }
        }
        Kind::Pg => {
            let dead = super::fixture::dead_pg_ledger(fx).await;
            assert!(matches!(
                dead.spend(Scope::Allowance(a)).await,
                Err(ReadError::Ledger(_))
            ));
            assert!(matches!(
                dead.spend(Scope::Cap(key)).await,
                Err(ReadError::Ledger(_))
            ));
            assert!(matches!(
                dead.audit(Scope::Cap(key)).await,
                Err(ReadError::Ledger(_))
            ));
            assert!(dead.spend_each(&[key]).await.is_err());
            assert!(matches!(
                dead.admission(Scope::Cap(key)).await,
                Err(ReadError::Ledger(_))
            ));
            assert!(matches!(dead.room(&a).await, Err(ReadError::Ledger(_))));
            assert!(matches!(dead.today(p).await, Err(ReadError::Ledger(_))));
            assert!(matches!(dead.overrun(&key).await, Err(ReadError::Ledger(_))));
            assert!(dead.cost_of(&ids).await.is_err());
        }
    }
}

/// C81: the room of an allowance is its cap AFTER every grant, against the number admission
/// counts, and it is the same cap a refusal names. A caller that kept the opening cap said "out of
/// money" for money the ledger would still admit (the scout after `grant`).
pub(super) async fn c81(fx: &Fixture) {
    let unit = fx.unit(usd(1_000), usd(1_000)).await;
    let akey = unit.akey;
    let room = || async { fx.ledger.room(&akey).await.must() };

    let r = room().await;
    assert_eq!(r.cap, usd(1_000), "the opening grant is the cap");
    assert_eq!(r.counted.at_most(), Usd::ZERO);
    assert_eq!(r.remaining(), Remaining::Left(usd(1_000)));

    let held = admit(fx, &unit.route(), 400).await;
    let r = room().await;
    assert_eq!(r.counted.at_most(), usd(400), "an open hold is counted");
    assert_eq!(r.remaining(), Remaining::Left(usd(600)));

    fx.ledger
        .grant(&akey, Cap::new(usd(500)).must(), IdemKey::from_test_name("c81"))
        .await
        .must();
    let r = room().await;
    assert_eq!(r.cap, usd(1_500), "a grant raises the cap");
    assert_eq!(r.remaining(), Remaining::Left(usd(1_100)));
    assert_eq!(
        r.counted,
        fx.ledger.admission(Scope::Allowance(akey)).await.must().counted,
        "the counted number is the one admission reads"
    );

    // What the read says fits is what the reserve admits, and past it the refusal names this cap.
    let (_a, got) = reserve_raw(fx, &unit.route(), new_key(), hold(1_101)).await;
    match got.must() {
        Reserve::Exhausted(Exhausted { limit: Limit::Allowance, cap, .. }) => assert_eq!(cap, r.cap),
        other => panic!("one past the room must be the allowance's limit, got {other:?}"),
    }
    admit(fx, &unit.route(), 1_100).await;
    assert_eq!(room().await.remaining(), Remaining::Left(Usd::ZERO));

    // A stated charge above its hold pushes the counted number past the cap.
    settle(fx, &held, stated(900)).await.must();
    assert_eq!(room().await.remaining(), Remaining::Over(usd(500)));

    let never = AllowanceKey::named("c81-never-opened");
    assert_eq!(
        fx.ledger.room(&never).await,
        Err(ReadError::AllowanceNotOpen(never)),
        "an unopened allowance is a refusal, never a zero room"
    );
}
