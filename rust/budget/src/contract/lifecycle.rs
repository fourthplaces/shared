//! C09, C10, C12, C16, C38: caps and seals, the seal and the settle, sweeps, idempotent setup.

use std::time::Duration;
use uuid::Uuid;

use crate::cap::Spent;
use crate::config::{Setup};
use crate::cost::CallCost;
use crate::engine::{Ended, Engine, Reserve, Route, Settlement};
use crate::errors::{
    AllowanceError, CapConflict, CapError, Exhausted, LifecycleError, Limit, NestError, OpenError, PayError, ReadError, SetupError, Stopped};
use crate::ids::{
    AllowanceKey, AmbientPayer, AnyPayer, Cap, DayCap, IdemKey, MeterState, Payer, SealReason,
    WorkKey,
};
use crate::pg::PgLedger;
use crate::reads::{Abandon, Applied, Charge, Counted, Page, Scope, Stale, Sum};
use crate::spend::Spend;
use crate::usd::Usd;

use super::fixture::{suite_policy, Fixture};
use super::kit::*;

fn floor(secs: u64) -> Duration {
    Duration::from_secs(secs)
}

fn batch(n: u32) -> std::num::NonZeroU32 {
    nz(n)
}

fn fresh_key() -> WorkKey {
    WorkKey::from(Uuid::new_v4())
}

fn final_of(total: i64) -> Sum {
    Sum::Final {
        total: usd(total),
        listed: Usd::ZERO,
    }
}

/// What a call on a spend whose cap ended (or whose ancestor ended) is told.
async fn stopped_by(spend: &Spend) -> Stopped {
    let n = count();
    match spend
        .pay(price(1), ok_with(CallCost::free(), &n))
        .await
        .must_err()
    {
        PayError::Stopped(s) => {
            assert_eq!(seen(&n), 0, "a refused call is never dispatched");
            s
        }
        other => panic!("expected the call to be stopped, got {other:?}"),
    }
}

async fn pay_stated(spend: &Spend, micro: i64) {
    let n = count();
    spend
        .pay(price(micro), ok_with(CallCost::stated(usd(micro)), &n))
        .await
        .must();
}

/// A reserve on `route` is refused `Sealed(reason)`.
async fn assert_sealed(fx: &Fixture, route: &Route, reason: SealReason) {
    let (_a, got) = reserve_raw(fx, route, new_key(), hold(1)).await;
    assert_eq!(got, Ok(Reserve::Sealed(reason)));
}

/// Every root meter a sweep may want, with the floor of one hour.
async fn stale_all(fx: &Fixture) -> Vec<Stale> {
    fx.ledger
        .stale_open_meters(
            floor(3_600),
            Page { limit: batch(1_000), after: None },
        )
        .await
        .must()
        .meters
}

async fn no_drift(fx: &Fixture, of: Counted) {
    assert_eq!(fx.ledger.audit_at(of).await.must(), vec![]);
}

/// The row of `r`, read back through a replay at the engine.
async fn replay_ended(fx: &Fixture, route: &Route, r: &Res) -> Option<Ended> {
    let (_a, got) = reserve_raw(fx, route, r.id, r.hold).await;
    match got.must() {
        Reserve::Replayed(rep) => rep.ended,
        other => panic!("expected a replay, got {other:?}"),
    }
}

pub(super) async fn c09(fx: &Fixture) {
    // ---- the closure level: one allowance, one attempt per key ----
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let akey = crate::fakes::test_allowance_key();
    let allowance = fx.allowance(payer, &akey, usd(1_000_000)).await.must();
    let k1 = fresh_key();
    let inside = allowance.clone();
    let capped = allowance
        .with_work(&k1, |spend| async move {
            pay_stated(&spend, 100).await;
            let e = inside.with_work(&k1, |_s| async {}).await.must_err();
            assert_eq!(e, CapError::KeyInUse, "one live closure per key");
            spend
        })
        .await
        .must();
    assert_eq!(capped.cap_spent, Spent::Sealed(final_of(100)));
    let ended_spend = capped.value;
    assert_eq!(
        fx.ledger.spend(Scope::Cap(k1)).await.must().sum(),
        final_of(100),
        "Capped.spent is the figure Scope::Cap reads later"
    );
    assert_eq!(
        allowance.with_work(&k1, |_s| async {}).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Finished
        },
        "a key is ONE attempt, for ever"
    );
    assert_eq!(
        stopped_by(&ended_spend).await,
        Stopped::Sealed {
            reason: SealReason::Finished
        }
    );

    // A sibling attempt opened at the engine is not ended by another attempt's end, and a second
    // key draws the SAME allowance.
    let sibling_key = fresh_key();
    let sibling = fx
        .engine
        .open_cap(akey.allowance(), &sibling_key)
        .await
        .must();
    assert_eq!(sibling, sibling_key.meter());
    let k2 = fresh_key();
    let second = allowance
        .with_work(&k2, |spend| async move { pay_stated(&spend, 50).await })
        .await
        .must();
    assert_eq!(second.cap_spent, Spent::Sealed(final_of(50)));
    assert_eq!(
        fx.ledger
            .spend_at(Counted::Allowance(akey.allowance()))
            .await
            .must()
            .sum(),
        final_of(150)
    );
    admit(fx, &Route::Cap(sibling), 10).await;

    // A sweep that seals while `f` runs: the next call is stopped, the end keeps the value.
    let k3 = fresh_key();
    let swept = allowance
        .with_work(&k3, |spend| async move {
            let route = Route::Cap(k3.meter());
            admit(fx, &route, 25).await;
            assert_eq!(fx.ledger.seal_swept(&k3).await, Ok(Applied::Now));
            assert_eq!(
                stopped_by(&spend).await,
                Stopped::Sealed {
                    reason: SealReason::Swept
                }
            );
            7
        })
        .await
        .must();
    assert_eq!(swept.value, 7, "the value survives a sweep");
    assert!(
        matches!(swept.cap_spent, Spent::Sealed(Sum::Open { open_calls: 1, .. })),
        "{:?}",
        swept.cap_spent
    );
    assert_eq!(
        allowance.with_work(&k3, |_s| async {}).await.must_err(),
        CapError::Sealed {
            reason: SealReason::Swept
        },
        "the end of f did not overwrite the sweep's reason"
    );

    // A nested cap's own end seals it alone; its spend counts at every level above.
    let k4 = fresh_key();
    let nested = allowance
        .with_work(&k4, |spend| async move {
            let sub = spend
                .with_cap(usd(1_000), |sub| async move {
                    pay_stated(&sub, 10).await;
                    sub
                })
                .await
                .must();
            assert_eq!(sub.cap_spent, Spent::Sealed(final_of(10)));
            assert_eq!(
                stopped_by(&sub.value).await,
                Stopped::Sealed {
                    reason: SealReason::Finished
                }
            );
            pay_stated(&spend, 5).await;
            // The root is still open and still counts what its sub-cap spent.
            assert_eq!(
                spend
                    .with_cap(usd(1_000_001), |_s| async {})
                    .await
                    .must_err(),
                NestError::ExceedsParent {
                    parent: usd(1_000_000),
                    asked: usd(1_000_001)
                }
            );
            let equal = spend.with_cap(usd(1_000_000), |_s| async {}).await.must();
            assert_eq!(equal.cap_spent, Spent::Sealed(final_of(0)));
        })
        .await
        .must();
    assert_eq!(nested.cap_spent, Spent::Sealed(final_of(15)));

    // ---- the engine level: seals, sweeps, nested caps ----
    // The root's seal seals its nested caps with the same reason.
    let fin = fx.unit(usd(1_000_000), usd(1_000)).await;
    let open_hold = admit(fx, &fin.route(), 100).await;
    assert_eq!(sum_of(fx.engine.seal(fin.root).await.must()).bounds_usd().1, usd(100));
    assert_sealed(fx, &Route::Cap(fin.root), SealReason::Finished).await;
    assert_sealed(fx, &fin.route(), SealReason::Finished).await;
    assert_eq!(
        fx.engine.open_nested(fin.root, usd(1), None).await.must_err(),
        NestError::Sealed {
            reason: SealReason::Finished
        }
    );
    assert_eq!(
        fx.open_cap_err(&fin, &fin.key).await,
        CapError::Sealed {
            reason: SealReason::Finished
        }
    );
    // Open holds survive the seal, and a settle on a sealed meter lands.
    assert!(matches!(charge(fx, open_hold.id).await, Charge::Held(_)));
    assert_eq!(
        sum_of(fx.engine.seal(fin.root).await.must()).bounds_usd().1,
        usd(100),
        "idempotent"
    );
    settle(fx, &open_hold, stated(40)).await.must();
    assert_eq!(charge(fx, open_hold.id).await, Charge::Stated(usd(40)));
    // A sweep of a sealed meter is Already, and the FIRST reason stays.
    assert_eq!(fx.ledger.seal_swept(&fin.key).await, Ok(Applied::Already));
    assert_sealed(fx, &fin.route(), SealReason::Finished).await;

    let sw = fx.unit(usd(1_000_000), usd(1_000)).await;
    assert_eq!(sw.root, sw.key.meter());
    let key_in_use = fx.open_cap_err(&sw, &sw.key).await;
    assert_eq!(key_in_use, CapError::KeyInUse);
    assert_eq!(fx.ledger.seal_swept(&sw.key).await, Ok(Applied::Now));
    assert_eq!(fx.ledger.seal_swept(&sw.key).await, Ok(Applied::Already));
    assert_sealed(fx, &Route::Cap(sw.root), SealReason::Swept).await;
    assert_sealed(fx, &sw.route(), SealReason::Swept).await;
    fx.engine.seal(sw.root).await.must();
    assert_sealed(fx, &sw.route(), SealReason::Swept).await;
    assert_eq!(
        fx.open_cap_err(&sw, &sw.key).await,
        CapError::Sealed {
            reason: SealReason::Swept
        }
    );
    // An unknown key cannot be swept (a nested cap has no key to name, so it cannot be asked for).
    let nested_only = fx.unit(usd(1_000_000), usd(1_000)).await;
    let ghost = WorkKey::from_test_name("no-such-attempt");
    assert_eq!(
        fx.ledger.seal_swept(&ghost).await,
        Err(LifecycleError::CapNotOpen(ghost))
    );
    admit(fx, &nested_only.route(), 1).await;

    // A nested cap ends alone: the root stays open and a sibling nested cap too.
    let alone = fx
        .engine
        .open_nested(nested_only.root, usd(500), None)
        .await
        .must();
    let beside = fx
        .engine
        .open_nested(nested_only.root, usd(500), None)
        .await
        .must();
    fx.engine.seal(alone).await.must();
    assert_sealed(fx, &Route::Cap(alone), SealReason::Finished).await;
    admit(fx, &Route::Cap(nested_only.root), 1).await;
    admit(fx, &Route::Cap(beside), 1).await;

    // A seal never touches an open hold of a swept meter, and a stale listing names the root's
    // WorkKey.
    let st = fx.unit(usd(1_000_000), usd(1_000)).await;
    admit(fx, &st.route(), 10).await;
    fx.clock.advance(Duration::from_secs(7_200));
    let listed = stale_all(fx).await;
    let mine = listed
        .iter()
        .find(|s| s.key == st.key)
        .must_with("listed by the ROOT's WorkKey");
    assert_eq!(mine.state, MeterState::Open);
    assert_eq!(
        listed.iter().filter(|s| s.key == st.key).count(),
        1,
        "a nested cap's hold lists its root, once"
    );
}

pub(super) async fn c10(fx: &Fixture) {
    let u = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let r = admit(fx, &u.route(), 500).await;
    assert_eq!(fx.ledger.seal_swept(&u.key).await, Ok(Applied::Now));
    fx.clock.advance(Duration::from_secs(7_200));
    let swept = fx
        .ledger
        .close_abandoned(Abandon::Caps(&[u.key]), floor(3_600), batch(100))
        .await
        .must();
    assert_eq!((swept.closed, swept.held), (1, usd(500)));
    assert_eq!(charge(fx, r.id).await, Charge::Unknown { bound: hold(500) });
    // The late Stated of a swept attempt is Corrected, never dropped.
    let late = settle(fx, &r, stated(120)).await.must();
    assert_eq!(
        late,
        Settlement::Corrected {
            was_unknown_at: usd(500),
            charged: usd(120)
        }
    );
    assert_eq!(charge(fx, r.id).await, Charge::Stated(usd(120)));

    // A settle on a Finished meter lands as a normal close.
    let done = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let h = admit(fx, &done.route(), 300).await;
    fx.engine.seal(done.root).await.must();
    assert_eq!(
        settle(fx, &h, stated(40)).await.must(),
        Settlement::Closed {
            held: usd(300),
            charged: crate::engine::Charged::Amount(usd(40))
        }
    );
    // And so does one on a swept meter whose hold nobody closed.
    let sw = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let h = admit(fx, &sw.route(), 300).await;
    fx.ledger.seal_swept(&sw.key).await.must();
    assert_eq!(
        settle(fx, &h, stated(40)).await.must(),
        Settlement::Closed {
            held: usd(300),
            charged: crate::engine::Charged::Amount(usd(40))
        }
    );
}

pub(super) async fn c12(fx: &Fixture) {
    // `u` is a root cap with a nested cap under it; holds sit on both levels.
    let u = fx.unit(usd(1_000_000), usd(500_000)).await;
    assert_ne!(u.root, u.leaf);
    let leaf_aged = admit(fx, &u.route(), 100).await;
    let root_aged = admit(fx, &Route::Cap(u.root), 150).await;
    let other = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let other_aged = admit(fx, &other.route(), 70).await;
    let swept = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let swept_aged = admit(fx, &swept.route(), 40).await;
    let finished = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let finished_aged = admit(fx, &finished.route(), 30).await;
    let (amb1, amb2) = (
        fx.ambient_payer(DayCap::Unmetered).await,
        fx.ambient_payer(DayCap::Unmetered).await,
    );
    let amb1_aged = admit(fx, &Route::Ambient(amb1), 100).await;
    let amb2_aged = admit(fx, &Route::Ambient(amb2), 90).await;
    fx.clock.advance(Duration::from_secs(7_200));
    let leaf_young = admit(fx, &u.route(), 11).await;
    let amb1_young = admit(fx, &Route::Ambient(amb1), 12).await;
    let only_young = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    admit(fx, &only_young.route(), 5).await;

    // Listing: one entry per root, by its oldest aged hold; a younger hold alone lists nothing.
    let listed = stale_all(fx).await;
    let of = |k: WorkKey| listed.iter().filter(|s| s.key == k).collect::<Vec<_>>();
    assert_eq!(of(u.key).len(), 1, "a family is listed once");
    assert_eq!(
        (of(u.key).first().map(|s| s.state)),
        Some(MeterState::Open)
    );
    assert!(
        of(only_young.key).is_empty(),
        "younger than the floor is not stale"
    );
    fx.ledger.seal_swept(&swept.key).await.must();
    fx.engine.seal(finished.root).await.must();
    let listed = stale_all(fx).await;
    let state_of = |k: WorkKey| listed.iter().find(|s| s.key == k).map(|s| s.state);
    assert_eq!(
        state_of(swept.key),
        Some(MeterState::Sealed(SealReason::Swept)),
        "a sealed meter's straggler is listed"
    );
    assert_eq!(
        state_of(finished.key),
        Some(MeterState::Sealed(SealReason::Finished))
    );

    // Meters(roots): the aged open holds of exactly those families, nested caps included.
    let day = |p: Payer| Counted::PayerDay(p.into(), today(fx));
    let ofs = [
        Counted::Meter(u.root),
        Counted::Meter(u.leaf),
        Counted::Allowance(u.allowance()),
        day(u.payer),
    ];
    let mut before = Vec::new();
    for of in ofs {
        before.push(fx.ledger.admission_at(of).await.must());
    }
    let r = fx
        .ledger
        .close_abandoned(Abandon::Caps(&[u.key]), floor(3_600), batch(100))
        .await
        .must();
    assert_eq!((r.closed, r.held, r.more), (2, usd(250), false));
    assert_eq!(
        charge(fx, leaf_aged.id).await,
        Charge::Unknown { bound: hold(100) }
    );
    assert_eq!(
        charge(fx, root_aged.id).await,
        Charge::Unknown { bound: hold(150) }
    );
    assert_eq!(
        replay_ended(fx, &u.route(), &leaf_aged).await,
        Some(Ended::Lost)
    );
    for (what, id) in [
        ("a younger hold", leaf_young.id),
        ("another meter's hold", other_aged.id),
        ("an ambient hold", amb1_aged.id),
    ] {
        assert!(
            matches!(charge(fx, id).await, Charge::Held(_)),
            "{what} stays open"
        );
    }
    for (of, was) in ofs.into_iter().zip(before) {
        assert_eq!(
            fx.ledger.admission_at(of).await.must(),
            was,
            "no counter moves"
        );
        no_drift(fx, of).await;
    }
    // A late settle of a closed hold is Corrected.
    assert!(matches!(
        settle(fx, &leaf_aged, stated(30)).await.must(),
        Settlement::Corrected { .. }
    ));

    // Whatever the seal state: sealed families are swept all the same, in one call for several.
    let r = fx
        .ledger
        .close_abandoned(
            Abandon::Caps(&[swept.key, finished.key, WorkKey::from_test_name("ghost")]),
            floor(3_600),
            batch(100),
        )
        .await
        .must();
    assert_eq!((r.closed, r.held), (2, usd(70)));
    for id in [swept_aged.id, finished_aged.id] {
        assert!(matches!(charge(fx, id).await, Charge::Unknown { .. }));
    }
    assert!(matches!(charge(fx, other_aged.id).await, Charge::Held(_)));
    let none = fx
        .ledger
        .close_abandoned(Abandon::Caps(&[]), floor(3_600), batch(100))
        .await
        .must();
    assert_eq!((none.closed, none.more), (0, false));

    // Ambient: only meterless aged rows, of any payer.
    let r = fx
        .ledger
        .close_abandoned(Abandon::Ambient, floor(3_600), batch(100))
        .await
        .must();
    assert_eq!((r.closed, r.held), (2, usd(190)));
    for id in [amb1_aged.id, amb2_aged.id] {
        assert!(matches!(charge(fx, id).await, Charge::Unknown { .. }));
    }
    assert!(matches!(charge(fx, amb1_young.id).await, Charge::Held(_)));
    assert!(
        matches!(charge(fx, leaf_young.id).await, Charge::Held(_)),
        "Ambient never touches a meter's hold"
    );
    for p in [amb1, amb2] {
        no_drift(fx, Counted::PayerDay(p.into(), today(fx))).await;
    }

    // Oldest first: with a batch of one, the older of two aged holds goes first.
    let seq = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let (first, second) = (admit(fx, &seq.route(), 1).await, {
        fx.clock.advance(Duration::from_secs(1));
        admit(fx, &seq.route(), 2).await
    });
    fx.clock.advance(Duration::from_secs(7_200));
    let one = fx
        .ledger
        .close_abandoned(Abandon::Caps(&[seq.key]), floor(3_600), batch(1))
        .await
        .must();
    assert_eq!((one.closed, one.held, one.more), (1, usd(1), true));
    assert!(matches!(charge(fx, first.id).await, Charge::Unknown { .. }));
    assert!(matches!(charge(fx, second.id).await, Charge::Held(_)));
}

pub(super) async fn c38(fx: &Fixture) {
    // `limit + 1` live aged holds ahead of one dead meter: paging with the cursor still finds it.
    const LIMIT: u32 = 3;
    let mut roots = Vec::new();
    for _ in 0..=LIMIT {
        let u = fx.unit(usd(1_000_000), usd(1_000_000)).await;
        admit(fx, &u.route(), 10).await;
        roots.push(u.key);
        fx.clock.advance(Duration::from_secs(1));
    }
    let dead = fx.unit(usd(1_000_000), usd(1_000_000)).await;
    let (a, b) = (
        admit(fx, &dead.route(), 10).await,
        admit(fx, &dead.route(), 20).await,
    );
    fx.clock.advance(Duration::from_secs(7_200));
    let mut page = Page {
        limit: batch(LIMIT),
        after: None,
    };
    let (mut found, mut pages) = (Vec::new(), 0);
    loop {
        let st = fx.ledger.stale_open_meters(floor(3_600), page).await.must();
        found.extend(st.meters.iter().map(|s| s.key));
        pages += 1;
        match st.next {
            Some(c) => {
                // A cursor belongs to its query: another floor is another query.
                let again = Page {
                    limit: batch(LIMIT),
                    after: Some(c.clone()),
                };
                assert_eq!(
                    fx.ledger
                        .stale_open_meters(floor(60), again)
                        .await
                        .must_err(),
                    ReadError::CursorMismatch
                );
                page = Page {
                    limit: batch(LIMIT),
                    after: Some(c),
                };
            }
            None => break,
        }
    }
    roots.push(dead.key);
    assert_eq!(
        found, roots,
        "every root once, oldest hold first, the dead one last"
    );
    assert!(pages >= 2);

    // `more` is true iff closed == limit, never because a meter listed had nothing to close.
    let ghost = WorkKey::from_test_name("ghost");
    let nothing = fx
        .ledger
        .close_abandoned(
            Abandon::Caps(&[ghost, roots.first().copied().must()]),
            floor(86_400 * 365),
            batch(1),
        )
        .await
        .must();
    assert_eq!((nothing.closed, nothing.more), (0, false));
    let roomy = fx
        .ledger
        .close_abandoned(Abandon::Caps(&[dead.key]), floor(3_600), batch(5))
        .await
        .must_with("sweep");
    assert_eq!((roomy.closed, roomy.more), (2, false));
    assert!(matches!(charge(fx, a.id).await, Charge::Unknown { .. }));
    assert!(matches!(charge(fx, b.id).await, Charge::Unknown { .. }));
}

pub(super) async fn c16(fx: &Fixture) {
    // ---- the payer ----
    let p = crate::fakes::test_payer();
    assert_eq!(
        fx.ledger.create_payer(p, DayCap::Unmetered).await,
        Ok(Applied::Now)
    );
    assert_eq!(
        fx.ledger.create_payer(p, DayCap::Unmetered).await,
        Ok(Applied::Already)
    );
    let limited = DayCap::Limited(usd(5));
    assert_eq!(
        fx.ledger.create_payer(p, limited).await,
        Err(SetupError::CapConflict(CapConflict {
            payer: p.into(),
            existing: DayCap::Unmetered,
            asked: limited
        }))
    );
    assert_eq!(
        fx.ledger.today(p.into()).await.must().cap,
        DayCap::Unmetered,
        "nothing written"
    );
    if fx.kind() == super::fixture::Kind::Pg {
        open_declares_idempotently(fx, p).await;
    }
    // `set_day_cap` changes the cap and applies to the next reserve the same day; it never
    // creates a payer.
    let u = fx.unit_for(p, usd(1_000_000), usd(1_000_000)).await;
    admit(fx, &u.route(), 600).await;
    fx.ledger
        .set_day_cap(p.into(), DayCap::Limited(usd(300)))
        .await
        .must();
    assert_eq!(
        fx.ledger.today(p.into()).await.must().cap,
        DayCap::Limited(usd(300))
    );
    let (_a, got) = reserve_raw(fx, &u.route(), new_key(), hold(1)).await;
    assert!(
        matches!(
            got,
            Ok(Reserve::Exhausted(Exhausted {
                limit: Limit::PayerDay,
                ..
            }))
        ),
        "{got:?}"
    );
    let nobody = crate::fakes::test_payer();
    assert_eq!(
        fx.ledger
            .set_day_cap(nobody.into(), DayCap::Unmetered)
            .await,
        Err(SetupError::UnknownPayer(AnyPayer::Capped(nobody)))
    );
    assert_eq!(
        fx.ledger.create_payer(nobody, DayCap::Unmetered).await,
        Ok(Applied::Now)
    );

    // ---- the allowance ----
    let ghost = crate::fakes::test_payer();
    let akey = crate::fakes::test_allowance_key();
    assert_eq!(
        fx.cap_ledger
            .allowance(ghost, &akey, usd(10))
            .await
            .must_err(),
        AllowanceError::UnknownPayer(ghost),
        "no lazy creation"
    );
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let first = fx
        .cap_ledger
        .allowance(payer, &akey, usd(1_000))
        .await
        .must();
    let cap = |n| Cap::new(usd(n)).must();
    let key = IdemKey::from_test_name("raise-1");
    assert_eq!(
        fx.ledger
            .grant(&akey, cap(500), key.clone())
            .await
            .must()
            .cap_now,
        usd(1_500)
    );
    assert_eq!(
        fx.ledger
            .grant(&akey, cap(500), key.clone())
            .await
            .must()
            .cap_now,
        usd(1_500),
        "a replay returns the cap now"
    );
    assert_eq!(
        fx.ledger.grant(&akey, cap(7), key.clone()).await,
        Err(SetupError::KeyConflict {
            allowance: akey,
            key: key.clone(),
            granted: cap(500),
            asked: cap(7)
        })
    );
    // The opening cap compares, not the current one: a grant never changes what a repeat means.
    let again = fx
        .cap_ledger
        .allowance(payer, &akey, usd(1_000))
        .await
        .must();
    for (handle, micro) in [(&first, 100), (&again, 50)] {
        let ended = handle
            .with_work(&fresh_key(), |spend| async move {
                pay_stated(&spend, micro).await
            })
            .await
            .must();
        assert_eq!(ended.cap_spent, Spent::Sealed(final_of(micro)));
    }
    assert_eq!(
        fx.ledger
            .spend_at(Counted::Allowance(akey.allowance()))
            .await
            .must()
            .sum(),
        final_of(150),
        "a repeat is the SAME allowance"
    );
    for asked in [1_500, 2_000, 1] {
        assert_eq!(
            fx.cap_ledger
                .allowance(payer, &akey, usd(asked))
                .await
                .must_err(),
            AllowanceError::NumbersChanged {
                existing: usd(1_000),
                asked: usd(asked)
            }
        );
    }
    assert_eq!(
        fx.ledger
            .grant(&akey, cap(1), IdemKey::from_test_name("raise-2"))
            .await
            .must()
            .cap_now,
        usd(1_501),
        "a refused repeat wrote nothing"
    );
    let other_payer = fx.capped_payer(DayCap::Unmetered).await;
    assert_eq!(
        fx.cap_ledger
            .allowance(other_payer, &akey, usd(1_000))
            .await
            .must_err(),
        AllowanceError::OwnerMismatch { existing: payer }
    );
    // The same idem key on another allowance is an independent grant; an unopened one is refused.
    let other = fx.unit(usd(100), usd(100)).await;
    assert_eq!(
        fx.ledger
            .grant(&other.akey, cap(7), key.clone())
            .await
            .must()
            .cap_now,
        usd(107)
    );
    let unopened = AllowanceKey::named("never-opened");
    assert_eq!(
        fx.ledger.grant(&unopened, cap(1), key.clone()).await,
        Err(SetupError::AllowanceNotOpen(unopened))
    );
    // A grant is money: a reserve refused for want of it is admitted after it.
    let small = fx.unit(usd(1_000), usd(1_000)).await;
    let (_a, got) = reserve_raw(fx, &small.route(), new_key(), hold(1_200)).await;
    assert!(matches!(
        got,
        Ok(Reserve::Exhausted(Exhausted {
            limit: Limit::Allowance,
            ..
        }))
    ));
    fx.ledger
        .grant(&small.akey, cap(500), key.clone())
        .await
        .must();
    admit(fx, &small.route(), 1_200).await;
    // cap 0 opens and every reserve is the allowance's limit.
    let zero = fx.unit(Usd::ZERO, Usd::ZERO).await;
    let (_a, got) = reserve_raw(fx, &zero.route(), new_key(), hold(1)).await;
    assert!(matches!(
        got,
        Ok(Reserve::Exhausted(Exhausted {
            limit: Limit::Allowance,
            ..
        }))
    ));
    // Ceilings only: an allowance above the day's remaining money is accepted; the day binds.
    let tight = fx.capped_payer(DayCap::Limited(usd(100))).await;
    let big = fx.unit_for(tight, usd(1_000_000), usd(1_000_000)).await;
    let (_a, got) = reserve_raw(fx, &big.route(), new_key(), hold(200)).await;
    assert!(matches!(
        got,
        Ok(Reserve::Exhausted(Exhausted {
            limit: Limit::PayerDay,
            ..
        }))
    ));

    // ---- nested caps ----
    let root = fx.unit(usd(1_000), usd(1_000)).await.root;
    let engine = &fx.engine;
    assert_eq!(
        engine.open_nested(root, usd(1_001), None).await.must_err(),
        NestError::ExceedsParent {
            parent: usd(1_000),
            asked: usd(1_001)
        },
        "never clamped"
    );
    let n1 = engine.open_nested(root, usd(1_000), None).await.must();
    let n2 = engine.open_nested(n1, usd(600), None).await.must();
    assert_eq!(
        engine.open_nested(n2, usd(601), None).await.must_err(),
        NestError::ExceedsParent {
            parent: usd(600),
            asked: usd(601)
        },
        "the parent's own max bounds a sub-cap, not the allowance"
    );
    let n3 = engine.open_nested(n2, usd(600), None).await.must();
    assert_eq!(
        engine.open_nested(n3, usd(1), None).await.must_err(),
        NestError::TooDeep
    );
    assert_eq!(
        fx.spend().with_cap(usd(1), |_s| async {}).await.must_err(),
        NestError::NotUnderCap
    );
}

/// `PgLedger::open` declares payers idempotently; the fake has no `open`, its builders replace it.
async fn open_declares_idempotently(fx: &Fixture, existing: Payer) {
    let open = |payers: Vec<(AnyPayer, DayCap)>| {
        let pool = fx.pg().pool.clone();
        let clock = fx.clock.clock();
        async move {
            PgLedger::open(
                pool,
                Setup {
                    policy: suite_policy(),
                    clock,
                    payers: &payers,
                },
            )
            .await
        }
    };
    let same = (AnyPayer::Capped(existing), DayCap::Unmetered);
    open(vec![same, same]).await.must_with("the same cap twice");
    let other = DayCap::Limited(usd(5));
    let e = open(vec![(AnyPayer::Capped(existing), other)])
        .await
        .must_err();
    assert_eq!(
        e,
        OpenError::CapConflict(CapConflict {
            payer: existing.into(),
            existing: DayCap::Unmetered,
            asked: other
        })
    );
    let fresh = AmbientPayer::from_test_name(&format!("open-{}", Uuid::new_v4()));
    let e = open(vec![
        (AnyPayer::Ambient(fresh), DayCap::Unmetered),
        (AnyPayer::Ambient(fresh), other),
    ])
    .await
    .must_err();
    assert!(matches!(e, OpenError::CapConflict(_)), "{e:?}");
    assert_eq!(
        fx.ledger.today(existing.into()).await.must().cap,
        DayCap::Unmetered,
        "a refused open writes nothing"
    );
}
