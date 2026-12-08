//! C67 and C68: the money bounds of the allowance level. Ceilings only (a cap sets nothing aside),
//! so what bounds a crash loop is that every attempt of one allowance draws from the same number.

use super::*;

use crate::engine::Settlement;
use crate::errors::LifecycleError;
use crate::ids::{Cap, IdemKey, MeterState};
use crate::reads::{Abandon, Page, Stale};

const H: i64 = 100;

/// Calls of `micro` until the first refusal: how many were admitted, and the refusal.
async fn fill(spend: &Spend, micro: i64) -> (u32, Exhausted) {
    let mut admitted = 0;
    loop {
        match pay_micro(spend, micro).await {
            Ok(()) => admitted += 1,
            Err(e) => return (admitted, e),
        }
    }
}

fn sum(total: i64) -> Spent {
    Spent::Sealed(Sum::Final {
        total: usd(total),
        listed: Usd::ZERO,
    })
}

// ---- C67 ----------------------------------------------------------------------------------------

pub(in crate::contract) async fn c67(fx: &Fixture) {
    two_allowances_share_the_day(fx).await;
    an_open_sets_nothing_aside(fx).await;
    a_crash_after_the_open(fx).await;
}

async fn two_allowances_share_the_day(fx: &Fixture) {
    // A day cap that is not a multiple of the hold, so "exactly floor(c/h)" is a real claim.
    let (c, calls) = (1_050, 8);
    let payer = fx.capped_payer(DayCap::Limited(usd(c))).await;
    let day = day_of(fx, payer);
    let (a, b) = (
        money_for(fx, payer, usd(c)).await,
        money_for(fx, payer, usd(c)).await,
    );

    let run = |m: &Money| {
        let handle = m.handle.clone();
        tokio::spawn(async move {
            handle
                .with_work(&fresh_key(), move |spend| async move {
                    let each = (0..calls).map(|_| {
                        let spend = spend.clone();
                        async move { pay_micro(&spend, H).await }
                    });
                    futures_util::future::join_all(each).await
                })
                .await
        })
    };
    let (ra, rb) = (run(&a), run(&b));
    let mut admitted = 0;
    for task in [ra, rb] {
        let capped = within("an attempt", task).await.must().must();
        for outcome in capped.value {
            match outcome {
                Ok(()) => admitted += 1,
                Err(e) => assert_eq!(e.limit, Limit::PayerDay, "{e:?}"),
            }
        }
    }
    assert_eq!(admitted, c / H, "exactly floor(c/h) across both allowances");
    assert!(counted(fx, day).await <= usd(c));
    assert_eq!(counted(fx, day).await, usd(c / H * H));
    assert_eq!(
        counted(fx, Counted::Allowance(a.aid))
            .await
            .checked_add(counted(fx, Counted::Allowance(b.aid)).await),
        Some(usd(c / H * H)),
        "the two allowances together are the day"
    );

    // The attempt that meets the full day ends with it: the refusal is its value, and it is
    // sealed, not failed.
    let ended = a
        .handle
        .with_work(
            &fresh_key(),
            |spend| async move { pay_micro(&spend, H).await },
        )
        .await
        .must();
    let e = refused_at(ended.value, Limit::PayerDay);
    assert_eq!(e.cap, usd(c));
    assert_eq!(e.settled, usd(c / H * H));
    assert_eq!(e.unconfirmed, Usd::ZERO);
    assert_eq!(ended.cap_spent, sum(0));
    no_drift(fx, day).await;
}

async fn an_open_sets_nothing_aside(fx: &Fixture) {
    let payer = fx.capped_payer(DayCap::Limited(usd(100))).await;
    let day = day_of(fx, payer);
    let before = fx.ledger.admission_at(day).await.must();

    // 10_000 is a hundred times what the day has: the open is Ok and takes nothing from it.
    let m = money_for(fx, payer, usd(10_000)).await;
    assert_eq!(fx.ledger.admission_at(day).await.must(), before);
    let opened = m
        .handle
        .with_work(&fresh_key(), |_spend| std::future::ready(()))
        .await
        .must();
    assert_eq!(opened.cap_spent, sum(0));
    assert_eq!(fx.ledger.admission_at(day).await.must(), before);

    // Nothing was set aside, so the whole day is still there to spend.
    let all = m
        .handle
        .with_work(
            &fresh_key(),
            |spend| async move { pay_micro(&spend, 100).await },
        )
        .await
        .must();
    all.value.must_with("the whole day was spendable");
    assert_eq!(counted(fx, day).await, usd(100));
}

async fn a_crash_after_the_open(fx: &Fixture) {
    let payer = fx.capped_payer(DayCap::Limited(usd(1_000))).await;
    let u = fx.unit_for(payer, usd(500), usd(500)).await;
    if fx.kind() == Kind::Fake {
        fx.fake().crash();
    }
    for of in [
        Counted::Allowance(u.aid),
        Counted::Meter(u.root),
        day_of(fx, payer),
    ] {
        assert_eq!(counted(fx, of).await, Usd::ZERO, "{of:?}");
        assert_eq!(unconfirmed(fx, of).await, Usd::ZERO, "{of:?}");
        no_drift(fx, of).await;
    }
    // The attempt that opened and died is still open; only the app's sweep ends it.
    assert_eq!(fx.open_cap_err(&u, &u.key).await, CapError::KeyInUse);
}

// ---- C68 ----------------------------------------------------------------------------------------

pub(in crate::contract) async fn c68(fx: &Fixture) {
    crash_loop(fx).await;
    zombie_and_successor(fx).await;
    grant_mid_attempt(fx).await;
    nested_across_attempts(fx).await;
    second_allowance_calls(fx).await;
    sweep_of_a_crashed_attempt(fx).await;
}

async fn crash_loop(fx: &Fixture) {
    let c = usd(1_000);
    let m = money(fx, DayCap::Unmetered, c).await;
    let allowance = Counted::Allowance(m.aid);
    let mut dead = Vec::new();
    let mut refused = None;
    for _ in 0..20 {
        // Each attempt reserves two holds and dies: the first settled Unknown, the second open.
        match crash_attempt(fx, &m.handle, fresh_key(), &[H, H], 1).await {
            Ok(d) => dead.push(d.key),
            Err(e) => {
                refused = Some(e);
                break;
            }
        }
        assert!(
            counted(fx, allowance).await <= c,
            "an attempt crossed the allowance"
        );
    }
    let e = refused.must_with("the loop must end on the allowance, not by running out of attempts");
    assert_eq!((e.limit, e.cap), (Limit::Allowance, c));
    assert_eq!(dead.len(), 5, "1000 / (2 x 100) attempts fit, and no more");
    assert_eq!(counted(fx, allowance).await, c);
    assert_eq!(
        unconfirmed(fx, allowance).await,
        c,
        "nothing settled: all of it is open or unknown"
    );
    if fx.kind() == Kind::Fake {
        // Process death on the fake: every open hold becomes Unknown at its hold, no counter moves.
        fx.fake().crash();
        assert_eq!(counted(fx, allowance).await, c);
    }

    // The next attempt through the real path is told, as a value, that the money is out.
    let last = m
        .handle
        .with_work(
            &fresh_key(),
            |spend| async move { pay_micro(&spend, H).await },
        )
        .await
        .must();
    refused_at(last.value, Limit::Allowance);
    assert_eq!(last.cap_spent, sum(0));
    assert!(fx.ledger.admission_at(allowance).await.must().counted.at_most() <= c);

    // A crashed attempt's key stays open until the sweep.
    for key in &dead {
        let ran = count();
        assert_eq!(
            m.handle.with_work(key, ran_closure(&ran)).await.must_err(),
            CapError::KeyInUse
        );
        assert_eq!(seen(&ran), 0);
    }
    no_drift(fx, allowance).await;
}

async fn zombie_and_successor(fx: &Fixture) {
    let c = 1_000;
    let m = money(fx, DayCap::Unmetered, usd(c)).await;
    let allowance = Counted::Allowance(m.aid);
    let (gate, runs) = (Arc::new(Notify::new()), count());

    // Attempt 1 is parked inside its one call, which holds 100.
    let zombie_key = fresh_key();
    let zombie = tokio::spawn({
        let (handle, gate, runs) = (m.handle.clone(), gate.clone(), runs.clone());
        async move {
            handle
                .with_work(&zombie_key, move |spend| async move {
                    spend
                        .pay(price(H), gated(&gate, &runs, CallCost::stated(usd(H))))
                        .await
                        .map(|b| b.paid_ref)
                })
                .await
        }
    });
    until("the zombie's call never started", || seen(&runs) == 1).await;

    // Attempt 2, a new key, runs to the cap while the zombie's hold is still counted.
    let successor = m
        .handle
        .with_work(&fresh_key(), |spend| async move { fill(&spend, H).await })
        .await
        .must();
    let (admitted, e) = successor.value;
    assert_eq!(
        i64::from(admitted),
        c / H - 1,
        "the zombie's hold is not free money"
    );
    assert_eq!((e.limit, e.cap), (Limit::Allowance, usd(c)));
    assert_eq!(counted(fx, allowance).await, usd(c));

    // The app sweeps the zombie's key, then the zombie's call finishes anyway.
    assert_eq!(
        fx.ledger.seal_swept(&zombie_key).await,
        Ok(Applied::Now)
    );
    gate.notify_one();
    let done = within("the zombie", zombie).await.must().must();
    let paid = done.value.must();
    assert_eq!(charge(fx, paid.id()).await, Charge::Stated(usd(H)));
    assert_eq!(
        done.cap_spent,
        sum(H),
        "the seal under a sweep keeps the first reason and still reads the sum"
    );
    assert!(counted(fx, allowance).await <= usd(c));
    assert_eq!(counted(fx, allowance).await, usd(c));
    assert_eq!(unconfirmed(fx, allowance).await, Usd::ZERO);
    fx.flush().await;
    for of in [
        allowance,
        Counted::Meter(zombie_key.meter()),
        day_of(fx, m.payer),
    ] {
        no_drift(fx, of).await;
    }
    assert_eq!(
        m.handle
            .with_work(&zombie_key, ran_closure(&count()))
            .await
            .must_err(),
        CapError::Sealed {
            reason: SealReason::Swept
        }
    );
}

async fn grant_mid_attempt(fx: &Fixture) {
    let original = usd(300);
    let m = money(fx, DayCap::Unmetered, original).await;
    let (ledger, akey) = (fx.ledger.clone(), m.akey);
    let got = m
        .handle
        .with_work(&fresh_key(), move |spend| async move {
            let before = fill(&spend, H).await;
            let granted = ledger
                .grant(&akey, Cap::new(usd(200)).must(), IdemKey::from_test_name("g1"))
                .await
                .must();
            let after = fill(&spend, H).await;
            (before, granted, after)
        })
        .await
        .must()
        .value;
    let ((admitted_before, e1), granted, (admitted_after, e2)) = got;
    assert_eq!((admitted_before, e1.cap), (3, original));
    assert_eq!(granted.cap_now, usd(500));
    assert_eq!(
        (admitted_after, e2.limit, e2.cap),
        (2, Limit::Allowance, usd(500)),
        "admitted past the old cap, refused at the new one"
    );

    // The grant is not part of the opening: asking for the original cap is still the same unit.
    fx.allowance(m.payer, &m.akey, original)
        .await
        .must_with("a later allowance() with the opening cap");
    assert_eq!(
        fx.allowance(m.payer, &m.akey, usd(500)).await.must_err(),
        AllowanceError::NumbersChanged {
            existing: original,
            asked: usd(500)
        }
    );
    no_drift(fx, Counted::Allowance(m.aid)).await;
}

async fn nested_across_attempts(fx: &Fixture) {
    let m = money(fx, DayCap::Unmetered, usd(1_000)).await;
    let allowance = Counted::Allowance(m.aid);
    for attempt in 0..3_i64 {
        let key = fresh_key();
        let (inner, spent) = {
            let capped = m
                .handle
                .with_work(&key, |spend| async move {
                    let sub = spend
                        .with_cap(usd(300), |sub| async move { fill(&sub, H).await })
                        .await
                        .must();
                    (sub.value, sub.cap_spent)
                })
                .await
                .must();
            capped.value
        };
        let (admitted, e) = inner;
        // Every attempt's sub-cap starts empty: it does not see the earlier attempts' nested spend.
        assert_eq!((admitted, e.limit, e.cap), (3, Limit::Meter, usd(300)));
        assert_eq!(spent, sum(300));
        // The allowance does see all of it, and so does the attempt's own root.
        assert_eq!(counted(fx, allowance).await, usd(300 * (attempt + 1)));
        assert_eq!(counted(fx, Counted::Meter(key.meter())).await, usd(300));
    }
    // 900 is spent. The fourth sub-cap has 300 of its own and the allowance has 100 left: one call
    // is admitted and the next is refused by the allowance, the first level that is full.
    let (admitted, e) = m
        .handle
        .with_work(&fresh_key(), |spend| async move {
            spend
                .with_cap(usd(300), |sub| async move { fill(&sub, H).await })
                .await
                .must()
                .value
        })
        .await
        .must()
        .value;
    assert_eq!(
        (admitted, e.limit, e.cap),
        (1, Limit::Allowance, usd(1_000))
    );
    assert_eq!(counted(fx, allowance).await, usd(1_000));
    no_drift(fx, allowance).await;
}

async fn second_allowance_calls(fx: &Fixture) {
    let c = usd(1_000);
    let m = money(fx, DayCap::Unmetered, c).await;

    let id = fx.engine.open_allowance(m.payer, &m.akey, c).await.must();
    assert_eq!(id, m.aid);
    assert_eq!(
        fx.engine.open_allowance(m.payer, &m.akey, c).await.must(),
        id,
        "the same id"
    );
    assert_eq!(
        fx.allowance(m.payer, &m.akey, usd(2_000)).await.must_err(),
        AllowanceError::NumbersChanged {
            existing: c,
            asked: usd(2_000)
        }
    );
    let other = fx.capped_payer(DayCap::Unmetered).await;
    assert_eq!(
        fx.allowance(other, &m.akey, c).await.must_err(),
        AllowanceError::OwnerMismatch { existing: m.payer }
    );
    // Nothing was written by the refusals: the cap is still the first one.
    let (admitted, e) = m
        .handle
        .with_work(&fresh_key(), |spend| async move { fill(&spend, H).await })
        .await
        .must()
        .value;
    assert_eq!((i64::from(admitted), e.cap), (1_000 / H, c));

    // After a grant, the original cap is still Ok, and another is still not.
    fx.ledger
        .grant(&m.akey, Cap::new(usd(500)).must(), IdemKey::from_test_name("g"))
        .await
        .must();
    fx.allowance(m.payer, &m.akey, c)
        .await
        .must_with("the opening cap after a grant");
    assert_eq!(
        fx.allowance(m.payer, &m.akey, usd(1_500)).await.must_err(),
        AllowanceError::NumbersChanged {
            existing: c,
            asked: usd(1_500)
        }
    );

    // Two concurrent first calls: both Ok, one allowance, ONE opening grant (a second would double
    // the cap).
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let akey = crate::fakes::test_allowance_key();
    let racers: Vec<_> = (0..8)
        .map(|_| {
            let ledger = fx.cap_ledger.clone();
            tokio::spawn(async move { ledger.allowance(payer, &akey, c).await.map(|_| ()) })
        })
        .collect();
    for racer in racers {
        within("a racing allowance()", racer).await.must().must();
    }
    let raced = fx.allowance(payer, &akey, c).await.must();
    let (admitted, e) = raced
        .with_work(&fresh_key(), |spend| async move { fill(&spend, H).await })
        .await
        .must()
        .value;
    assert_eq!(
        (i64::from(admitted), e.cap),
        (1_000 / H, c),
        "one opening grant"
    );
    no_drift(fx, Counted::Allowance(akey.allowance())).await;
}

async fn sweep_of_a_crashed_attempt(fx: &Fixture) {
    let m = money(fx, DayCap::Unmetered, usd(1_000)).await;
    let allowance = Counted::Allowance(m.aid);
    let day = day_of(fx, m.payer);

    // A crashed attempt: three open holds on its root and one on a sub-cap under it.
    let dead = crash_attempt(fx, &m.handle, fresh_key(), &[H, H, H], 0)
        .await
        .must_with("the allowance has room");
    let nested = fx.engine.open_nested(dead.meter, usd(500), None).await.must();
    let under = admit(fx, &Route::Cap(nested), H).await;

    fx.clock.advance(Duration::from_secs(3_600));
    let floor = Duration::from_secs(60);
    let limit = nz(10);
    let page = || Page { limit, after: None };
    // Earlier parts of this check left their own dead attempts on the ledger: this one's entry is
    // the one named by its key.
    let stale = fx.ledger.stale_open_meters(floor, page()).await.must();
    let mine: Vec<&Stale> = stale.meters.iter().filter(|s| s.key == dead.key).collect();
    assert_eq!(
        mine,
        vec![&Stale {
            key: dead.key,
            state: MeterState::Open
        }],
        "one entry per ROOT (its sub-cap's hold lists nothing of its own), with the key the app registered the attempt under"
    );
    assert_eq!(stale.next, None, "six dead attempts fit one page");
    let moved = (
        counted(fx, allowance).await,
        unconfirmed(fx, allowance).await,
        counted(fx, day).await,
    );
    assert_eq!(moved.0, usd(4 * H));

    // The sweep seals the root; an unknown key is not its to seal (a nested cap has no key to name).
    let ghost = fresh_key();
    assert_eq!(
        fx.ledger.seal_swept(&ghost).await,
        Err(LifecycleError::CapNotOpen(ghost))
    );
    assert_eq!(fx.ledger.seal_swept(&dead.key).await, Ok(Applied::Now));
    let stale = fx.ledger.stale_open_meters(floor, page()).await.must();
    assert_eq!(
        stale
            .meters
            .iter()
            .find(|s| s.key == dead.key)
            .map(|s| s.state),
        Some(MeterState::Sealed(SealReason::Swept))
    );

    // Its open holds are closed Unknown at their holds, the sub-cap's included.
    let swept = fx
        .ledger
        .close_abandoned(Abandon::Caps(&[dead.key]), floor, limit)
        .await
        .must();
    assert_eq!(
        (swept.closed, swept.held, swept.more),
        (4, usd(4 * H), false)
    );
    for r in dead.holds.iter().chain([&under]) {
        assert_eq!(charge(fx, r.id).await, Charge::Unknown { bound: hold(H) });
    }

    // Money never moved for the sweep.
    assert_eq!(
        (
            counted(fx, allowance).await,
            unconfirmed(fx, allowance).await,
            counted(fx, day).await
        ),
        moved
    );
    for of in [
        allowance,
        day,
        Counted::Meter(dead.meter),
        Counted::Meter(nested),
    ] {
        no_drift(fx, of).await;
    }

    // The key is ended for good; a new key on the same allowance opens at once.
    assert_eq!(
        m.handle
            .with_work(&dead.key, ran_closure(&count()))
            .await
            .must_err(),
        CapError::Sealed {
            reason: SealReason::Swept
        }
    );
    let fresh = m
        .handle
        .with_work(
            &fresh_key(),
            |spend| async move { pay_micro(&spend, H).await },
        )
        .await
        .must();
    fresh.value.must();
    assert_eq!(counted(fx, allowance).await, usd(5 * H));

    // A call of the dead attempt that finishes late corrects its Unknown row: the stated cost is
    // what counts from then on.
    let late = settle(fx, dead.holds.first().must(), stated(40))
        .await
        .must();
    assert_eq!(
        late,
        Settlement::Corrected {
            was_unknown_at: usd(H),
            charged: usd(40)
        }
    );
    assert_eq!(counted(fx, allowance).await, usd(5 * H - 60));
    for of in [allowance, day, Counted::Meter(dead.meter)] {
        no_drift(fx, of).await;
    }
}
