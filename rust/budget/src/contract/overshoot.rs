//! C84: started jobs may pass an allowance by one shared overshoot. The payer day remains a hard
//! admission boundary for capped and ambient calls, including concurrent jobs and nested started jobs.
//! C86: nested caps also stay hard. Midnight uses the reservation day, and unknown costs stay counted.

use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::join_all;

use crate::config::CancelCheck;
use crate::cost::CallCost;
use crate::errors::{Exhausted, Limit, NestError, PayError};
use crate::ids::{AllowanceId, AnyPayer, DayCap, MeterId, Payer};
use crate::reads::{Counted, Scope};
use crate::spend::Spend;
use crate::usd::Usd;
use crate::util::lock;

use super::fixture::{Fixture, SUITE_OVERSHOOT_MICRO_USD};
use super::kit::*;

pub(super) async fn c84(fx: &Fixture) {
    a_job_is_stopped_at_the_overshoot_at_every_limit(fx).await;
    jobs_at_once_share_one_overshoot_per_limit(fx).await;
    a_spend_that_outlives_its_job_is_weighed_at_the_limit_again(fx).await;
    an_overrun_is_not_a_stop_inside_a_job(fx).await;
    caps_and_switches_under_a_job_keep_its_overshoot(fx).await;
    the_day_cap_stays_hard_inside_started_jobs(fx).await;
    a_started_job_crosses_midnight_without_moving_old_holds(fx).await;
    payer_day_evidence_survives_nested_and_switched_spends(fx).await;
}

/// C86: a run's own cap is a hard cap for a started job. The overshoot is one number for the job, against the limits the job has
/// itself (its allowance). It is not handed out again to every cap the job opens under itself: a run's cap is the
/// share the run was given, and a run that may spend its share plus the overshoot has been given more than its share. Founder,
/// 2026-10-20, "Go ahead with one and two." (to making a nested cap a hard cap).
pub(super) async fn c86(fx: &Fixture) {
    a_cap_opened_under_a_started_job_is_refused_at_its_share(fx).await;
}

/// The one limit every scenario but the day one binds on.
const LIMIT: i64 = 1_000;
/// One call's hold, and its cost: a call that costs what it held leaves no overrun.
const H: i64 = 100;

fn over() -> i64 {
    i64::from(SUITE_OVERSHOOT_MICRO_USD.get())
}

/// Where a started job is stopped when `limit` is the one tight limit at `LIMIT`: only the allowance takes the overshoot.
fn stopped_at(limit: Limit) -> i64 {
    match limit {
        Limit::Meter | Limit::PayerDay => LIMIT,
        Limit::Allowance => LIMIT + over(),
        Limit::Overrun => panic!("an overrun is not a limit a scenario binds on"),
    }
}

/// Where the counter of the one binding limit is read.
enum At {
    Meter(MeterId),
    Allowance(AllowanceId),
    Day(Payer),
}

/// A Spend whose only tight limit is `limit`, at `LIMIT`: the other two levels are far above anything a scenario spends.
async fn bound(fx: &Fixture, limit: Limit) -> (Spend, At) {
    match limit {
        Limit::Meter => {
            let u = fx.unit(usd(1_000_000), usd(LIMIT)).await;
            assert_ne!(u.root, u.meter(), "the unit's route is a nested cap");
            (fx.unit_spend(&u), At::Meter(u.meter()))
        }
        Limit::Allowance => {
            let u = fx.unit(usd(LIMIT), usd(1_000_000)).await;
            assert_eq!(u.root, u.meter(), "the unit's route is a root cap");
            (fx.unit_spend(&u), At::Allowance(u.allowance()))
        }
        Limit::PayerDay => {
            let payer = fx.capped_payer(DayCap::Limited(usd(LIMIT))).await;
            let u = fx.unit_for(payer, usd(1_000_000), usd(1_000_000)).await;
            (fx.unit_spend(&u), At::Day(payer))
        }
        Limit::Overrun => panic!("an overrun is not a limit a scenario binds on"),
    }
}

async fn counted(fx: &Fixture, at: &At) -> Usd {
    let read = match at {
        At::Meter(m) => fx.ledger.admission_at(Counted::Meter(*m)).await,
        At::Allowance(a) => fx.ledger.admission_at(Counted::Allowance(*a)).await,
        At::Day(p) => {
            fx.ledger
                .admission(Scope::PayerDay {
                    payer: AnyPayer::Capped(*p),
                    day: today(fx),
                })
                .await
        }
    };
    read.must().counted.at_most()
}

/// One call of hold and cost `h`, which must be admitted.
async fn pay_ok(spend: &Spend, h: i64, ran: &Arc<AtomicUsize>) {
    spend
        .pay(price(h), ok_with(CallCost::stated(usd(h)), ran))
        .await
        .must_with("a call inside the limit plus the overshoot");
}

/// One call of hold `h`, which must be refused for money.
async fn pay_refused(spend: &Spend, h: i64, ran: &Arc<AtomicUsize>) -> Exhausted {
    match spend
        .pay(price(h), ok_with(CallCost::stated(usd(h)), ran))
        .await
    {
        Err(PayError::OutOfMoney(e)) => e,
        Err(other) => panic!("expected a refusal for money, got {other:?}"),
        Ok(_) => panic!("expected a refusal for money, the call went out"),
    }
}

/// Calls of `h` until one is refused: how many went out, and the refusal.
async fn fill(spend: &Spend, h: i64, ran: &Arc<AtomicUsize>) -> (i64, Exhausted) {
    let mut went = 0;
    loop {
        match spend
            .pay(price(h), ok_with(CallCost::stated(usd(h)), ran))
            .await
        {
            Ok(_) => went += 1,
            Err(PayError::OutOfMoney(e)) => return (went, e),
            Err(other) => panic!("expected a call or a refusal for money, got {other:?}"),
        }
        assert!(went < 10_000, "a started job that is never stopped");
    }
}

async fn a_job_is_stopped_at_the_overshoot_at_every_limit(fx: &Fixture) {
    // At the allowance, with only that one tight at LIMIT: up to the limit a job and a plain call are weighed alike.
    // At the limit a plain call on the same cap, at the same moment, is refused and the job's call goes out. The job goes on until
    // counted-plus-hold would pass limit + overshoot, and its refusal names the same limit, with the limit as `cap` and the counted
    // money above it: `Exhausted` is the same shape at the limit plus the overshoot as at the limit. A nested cap is not in this loop: it has no
    // overshoot past its limit, so there is no call a job makes that a plain call is refused (a run's own cap is a hard cap, the founder 2026-10-20; C86).
    for limit in [Limit::Allowance] {
        let (spend, at) = bound(fx, limit).await;
        let ran = count();
        let plain = spend.clone();
        let (went, at_the_limit, refused_at_the_overshoot) = {
            let ran = ran.clone();
            spend
                .with_room(hold(H), move |job| async move {
                    for _ in 0..LIMIT / H {
                        pay_ok(&job, H, &ran).await;
                    }
                    let at_the_limit = pay_refused(&plain, H, &ran).await;
                    pay_ok(&job, H, &ran).await;
                    let (more, e) = fill(&job, H, &ran).await;
                    (LIMIT / H + 1 + more, at_the_limit, e)
                })
                .await
                .must()
        };
        let cell = format!("{limit:?}");
        assert_eq!(went, (LIMIT + over()) / H, "{cell}: calls that went out");
        assert_eq!(at_the_limit.limit, limit, "{cell}: a plain call is refused at the limit");
        assert_eq!(at_the_limit.cap, usd(LIMIT), "{cell}");
        assert_eq!(refused_at_the_overshoot.limit, limit, "{cell}: the job is stopped by the same limit");
        assert_eq!(refused_at_the_overshoot.cap, usd(LIMIT), "{cell}: cap stays the limit");
        assert_eq!(refused_at_the_overshoot.asked, usd(H), "{cell}");
        let held = refused_at_the_overshoot
            .settled
            .checked_add(refused_at_the_overshoot.unconfirmed)
            .must();
        assert_eq!(held, usd(went * H), "{cell}: the counted money above the cap");
        assert!(held > refused_at_the_overshoot.cap, "{cell}");
        fx.flush().await;
        assert_eq!(counted(fx, &at).await, usd(went * H), "{cell}: the sharp number");
        // After the job the room is gone: a plain call is refused at the limit again.
        let after = pay_refused(&spend, 1, &ran).await;
        assert_eq!((after.limit, after.cap), (limit, usd(LIMIT)), "{cell}");
    }
}

async fn jobs_at_once_share_one_overshoot_per_limit(fx: &Fixture) {
    // The overshoot is per limit, not per job. Three jobs started together on room for one, each with 64 racers: exactly as many calls
    // go out as fit under the limit plus the overshoot in all (and for a nested cap, the limit itself), and the counter lands on
    // that number and not a call over. An overshoot taken per job would let three times of it through; a decision outside the lock would
    // let racers through together.
    const RACE_H: i64 = 10;
    for limit in [Limit::Meter, Limit::Allowance, Limit::PayerDay] {
        let (spend, at) = bound(fx, limit).await;
        let ran = count();
        let jobs = join_all((0..3).map(|_| {
            let (spend, ran) = (spend.clone(), ran.clone());
            async move {
                spend
                    .with_room(hold(RACE_H), move |job| async move {
                        join_all((0..64).map(|_| {
                            let (job, ran) = (job.clone(), ran.clone());
                            async move {
                                job.pay(price(RACE_H), ok_with(CallCost::stated(usd(RACE_H)), &ran))
                                    .await
                            }
                        }))
                        .await
                    })
                    .await
            }
        }))
        .await;
        let mut went = 0;
        for results in jobs {
            for r in results.must_with("each job had room to start") {
                match r {
                    Ok(_) => went += 1,
                    Err(PayError::OutOfMoney(e)) => assert_eq!(e.limit, limit, "{limit:?}"),
                    Err(other) => panic!("{limit:?}: neither a call nor a refusal for money: {other:?}"),
                }
            }
        }
        assert_eq!(went, stopped_at(limit) / RACE_H, "{limit:?}: calls that went out");
        fx.flush().await;
        assert_eq!(
            counted(fx, &at).await,
            usd(stopped_at(limit)),
            "{limit:?}: counted lands where the job is stopped"
        );
    }
}

async fn a_spend_that_outlives_its_job_is_weighed_at_the_limit_again(fx: &Fixture) {
    // The room is lent for the job, not for whoever holds a clone. Counted money is past the limit and inside the limit plus the overshoot, so a clone
    // that was still on the job would be admitted and one that is plain again is refused. Two ways a job ends are tried: its closure
    // returning, and its future being dropped. The allowance is the limit, because it is the one a job may pass: a nested cap has no overshoot
    // past its limit, so a clone could not tell the job's room from its own there (C86).
    let (spend, _) = bound(fx, Limit::Allowance).await;
    let ran = count();
    let returned = {
        let ran = ran.clone();
        spend
            .with_room(hold(H), move |job| async move {
                for _ in 0..=LIMIT / H {
                    pay_ok(&job, H, &ran).await;
                }
                job
            })
            .await
            .must()
    };
    let e = pay_refused(&returned, H, &ran).await;
    assert_eq!(e.limit, Limit::Allowance, "a clone that outlived its job");

    let (spend, _) = bound(fx, Limit::Allowance).await;
    for _ in 0..LIMIT / H - 1 {
        pay_ok(&spend, H, &ran).await;
    }
    let slot: Arc<Mutex<Option<Spend>>> = Arc::new(Mutex::new(None));
    let started = {
        let slot = slot.clone();
        tokio::time::timeout(
            Duration::from_millis(100),
            spend.with_room(hold(H), move |job| async move {
                *lock(&slot) = Some(job);
                std::future::pending::<()>().await;
            }),
        )
        .await
    };
    assert!(started.is_err(), "the job never returns, so only the timeout ends it");
    let dropped = lock(&slot).take().must_with("the job ran and left its Spend");
    // Counted is 900 and the call asks for 150: a Spend still on the job would be admitted (1050 is inside the limit plus the overshoot), a plain one is
    // refused (1050 is past the limit).
    let e = pay_refused(&dropped, H + H / 2, &ran).await;
    assert_eq!(e.limit, Limit::Allowance, "a clone of a job whose future was dropped");
}

async fn an_overrun_is_not_a_stop_inside_a_job(fx: &Fixture) {
    // A call billed above its hold stops its meter for every plain call after it. Inside a job that would end the job at its next
    // call, which is the half-done job the overshoot exists to prevent: the excess is already counted, so the overshoot bounds it. After
    // the job the stop is as it always was. The meter here is a nested cap, so what bounds the job is its own limit, with no
    // overshoot (C86).
    let u = fx.unit(usd(1_000_000), usd(LIMIT)).await;
    let spend = fx.unit_spend(&u);
    let ran = count();
    let hub = fx.hub.clone();
    let went = {
        let ran = ran.clone();
        spend
            .with_room(hold(H), move |job| async move {
                job.pay(price(H), ok_with(CallCost::stated(usd(4 * H)), &ran))
                    .await
                    .must_with("the call that is billed four times its hold");
                hub.flush(Duration::from_secs(30))
                    .await
                    .must_with("the overrunning settle landed");
                // Counted is four holds now, three of them excess, and the next call is inside the limit all the same.
                pay_ok(&job, H, &ran).await;
                fill(&job, H, &ran).await.0 + 2
            })
            .await
            .must()
    };
    assert!(
        fx.ledger.overrun_at(u.leaf).await.must().is_some(),
        "the meter overran, or this proves nothing"
    );
    let counted_first = 4 * H + H;
    assert_eq!(
        went,
        1 + 1 + (LIMIT - counted_first) / H,
        "calls that went out after the overrun, to the limit"
    );
    fx.flush().await;
    let e = pay_refused(&spend, 1, &ran).await;
    assert_eq!(e.limit, Limit::Overrun, "a plain call after the job meets the stop");
}

async fn caps_and_switches_under_a_job_keep_its_overshoot(fx: &Fixture) {
    // A cap opened under the job's Spend and a switchable copy of it are the job's work, so both keep the job's overshoot at the allowance.
    // The sub-cap's own limit is its max and no more (C86), so what lets it pass the allowance's limit is the allowance's overshoot and not
    // an overshoot of its own: the job's own six calls leave the allowance room for six more under its limit plus the overshoot, the sub-cap is stopped by its max
    // after five, and the money it spent is past the allowance's limit all the same. The switched copy then takes exactly what is left
    // under the limit plus the overshoot. An open that asks for more than its parent still fails `ExceedsParent`, whatever the job's overshoot.
    let u = fx.unit(usd(LIMIT), usd(1_000_000)).await;
    assert_eq!(u.root, u.meter(), "the unit's route is a root cap, so the allowance is the one limit with an overshoot");
    let spend = fx.unit_spend(&u);
    let ran = count();
    let (sub, left, switched_refusal, too_big) = {
        let ran = ran.clone();
        spend
            .with_room(hold(H), move |job| async move {
                for _ in 0..6 {
                    pay_ok(&job, H, &ran).await;
                }
                let capped = job
                    .with_cap(usd(LIMIT / 2), {
                        let ran = ran.clone();
                        move |sub| async move { fill(&sub, H, &ran).await }
                    })
                    .await
                    .must();
                let (work, _stop) = job.cancellable();
                let left = LIMIT + over() - (6 + capped.value.0) * H;
                pay_ok(&work, left, &ran).await;
                let switched_refusal = pay_refused(&work, 1, &ran).await;
                let too_big = job
                    .with_cap(usd(2 * LIMIT), |_sub| async move {})
                    .await
                    .map(|_| ());
                (capped.value, left, switched_refusal, too_big)
            })
            .await
            .must()
    };
    let (sub_went, sub_refusal) = sub;
    assert_eq!(sub_went, LIMIT / 2 / H, "calls through the sub-cap: its own max and not a call over");
    assert_eq!(sub_refusal.limit, Limit::Meter);
    assert_eq!(sub_refusal.cap, usd(LIMIT / 2), "the sub-cap's own max is the cap");
    assert!(
        (6 + sub_went) * H > LIMIT,
        "the job and its sub-cap passed the allowance's limit, or this proves nothing"
    );
    assert!(left > 0, "the switched copy had room under the limit plus the overshoot, or this proves nothing");
    assert_eq!(switched_refusal.limit, Limit::Allowance, "the switched copy is stopped at the allowance's limit plus the overshoot");
    assert_eq!(switched_refusal.cap, usd(LIMIT));
    assert!(
        matches!(too_big, Err(NestError::ExceedsParent { .. })),
        "{too_big:?}"
    );
    fx.flush().await;
    assert_eq!(
        counted(fx, &At::Allowance(u.allowance())).await,
        usd(LIMIT + over()),
        "the job, its sub-cap and its switched copy together reached the allowance's limit plus the overshoot"
    );
}

async fn the_day_cap_stays_hard_inside_started_jobs(fx: &Fixture) {
    let ran = &count();
    let p = fx.ambient_payer(DayCap::Limited(usd(LIMIT))).await;
    let spend = fx.ambient_spend(p, CancelCheck::never());
    spend.with_room(hold(H), |job| async move {
        let (went, refusal) = fill(&job, H, ran).await;
        assert_eq!(went, LIMIT / H);
        assert_eq!(refusal.limit, Limit::PayerDay);
    }).await.must();
    fx.flush().await;
    assert_eq!(counted_day(fx, p).await.counted.at_most(), usd(LIMIT));

    let (spend, at) = bound(fx, Limit::PayerDay).await;
    spend.with_room(hold(H), |job| async move {
        job.with_room(hold(H), |inner| async move {
            let (went, refusal) = fill(&inner, H, ran).await;
            assert_eq!(went, LIMIT / H);
            assert_eq!((refusal.limit, refusal.cap), (Limit::PayerDay, usd(LIMIT)));
        }).await.must();
        assert_eq!(pay_refused(&job, 1, ran).await.limit, Limit::PayerDay);
    }).await.must();
    fx.flush().await;
    assert_eq!(counted(fx, &at).await, usd(LIMIT));
}

async fn a_cap_opened_under_a_started_job_is_refused_at_its_share(fx: &Fixture) {
    // The shape core runs: the job is started on the allowance's cap, and one run inside it opens `with_cap(SHARE)` and pays through
    // that. The run is refused at SHARE exactly, with no call past it; the job's own calls, on the same Spend that opened the run's
    // cap, go on to the allowance's limit plus the overshoot. So the same job meets both rules in one pass: a hard cap on the run,
    // the overshoot on the allowance. The sub-cap's calls count in the allowance as well, so what the job has spent in all is read once.
    const SHARE: i64 = 400;
    let (spend, at) = bound(fx, Limit::Allowance).await;
    let ran = count();
    let (run, own_went, own_refusal) = {
        let ran = ran.clone();
        spend
            .with_room(hold(H), move |job| async move {
                let run = job
                    .with_cap(usd(SHARE), {
                        let ran = ran.clone();
                        move |run| async move { fill(&run, H, &ran).await }
                    })
                    .await
                    .must();
                let (own_went, own_refusal) = fill(&job, H, &ran).await;
                (run.value, own_went, own_refusal)
            })
            .await
            .must()
    };
    let (run_went, run_refusal) = run;
    assert_eq!(run_went, SHARE / H, "calls through the run's cap: its share and not a call over");
    assert_eq!(run_refusal.limit, Limit::Meter, "the run is refused by its own cap");
    assert_eq!(run_refusal.cap, usd(SHARE));
    assert_eq!(run_refusal.asked, usd(H));
    let run_held = run_refusal.settled.checked_add(run_refusal.unconfirmed).must();
    assert_eq!(run_held, usd(SHARE), "the run's counted money is its share, with nothing above the cap");

    assert_eq!(
        run_went + own_went,
        (LIMIT + over()) / H,
        "the job as a whole goes to the allowance's limit plus the overshoot"
    );
    assert_eq!(own_refusal.limit, Limit::Allowance, "the job is stopped by its allowance, not by the run's cap");
    assert_eq!(own_refusal.cap, usd(LIMIT));
    fx.flush().await;
    let in_all = counted(fx, &at).await;
    assert_eq!(in_all, usd((run_went + own_went) * H), "the allowance counted what the run and the job spent");
    assert!(in_all > usd(LIMIT), "the job did pass the allowance's limit, or this proves nothing");
}

async fn a_started_job_crosses_midnight_without_moving_old_holds(fx: &Fixture) {
    let p = fx.capped_payer(DayCap::Limited(usd(LIMIT))).await;
    let u = fx.unit_for(p, usd(100_000), usd(100_000)).await;
    let spend = fx.unit_spend(&u);
    let day_before = today(fx);
    spend.with_room(hold(H), |job| async move {
        let held = admit(fx, &u.route(), 600).await;
        let unknown_call = admit(fx, &u.route(), 400).await;
        settle(fx, &unknown_call, unknown(None)).await.must();
        let ran = count();
        let refusal = pay_refused(&job, 1, &ran).await;
        assert_eq!((refusal.limit, refusal.unconfirmed), (Limit::PayerDay, usd(LIMIT)));
        fx.clock.advance(Duration::from_secs(24 * 3_600));
        pay_ok(&job, LIMIT, &ran).await;
        assert_eq!(pay_refused(&job, 1, &ran).await.limit, Limit::PayerDay);
        // An old key replays even when today's cap has filled; it cannot reserve again.
        let (_, replay) = reserve_raw(fx, &u.route(), held.id, hold(600)).await;
        assert!(matches!(replay.must(), crate::engine::Reserve::Replayed(_)));
        settle(fx, &held, stated(200)).await.must();
        fx.flush().await;
        assert_eq!(fx.ledger.admission(Scope::PayerDay { payer: p.into(), day: day_before }).await.must().counted.at_most(), usd(600));
        assert_eq!(fx.ledger.today(p.into()).await.must().buckets.parts().stated, usd(LIMIT));
    }).await.must();
}

async fn payer_day_evidence_survives_nested_and_switched_spends(fx: &Fixture) {
    let (spend, _) = bound(fx, Limit::PayerDay).await;
    assert_eq!(spend.daily_limit_refusal(), None);
    let refused = spend.with_cap(usd(10_000), |sub| async move {
        let (switched, _cancel) = sub.cancellable();
        switched.with_room(hold(H), |job| async move {
            let ran = count();
            fill(&job, H, &ran).await.1
        }).await.must()
    }).await.must().value;
    assert_eq!(spend.daily_limit_refusal(), Some(refused));
    assert_eq!(refused.day, today(fx));
    assert_eq!(refused.resets_at().date_naive(), refused.day.date().succ_opt().must());
    let (other, _) = bound(fx, Limit::PayerDay).await;
    assert_eq!(other.daily_limit_refusal(), None, "another work attempt has no evidence");
    other.with_room(hold(LIMIT + 1), |_job| async {}).await.must_err();
    let start_refusal = other.daily_limit_refusal().must();
    assert_eq!((start_refusal.limit, start_refusal.asked), (Limit::PayerDay, usd(LIMIT + 1)));
    let (allowance, _) = bound(fx, Limit::Allowance).await;
    allowance.with_room(hold(LIMIT + 1), |_job| async {}).await.must_err();
    assert_eq!(allowance.daily_limit_refusal(), None, "allowance refusal is not a daily pause");
}
