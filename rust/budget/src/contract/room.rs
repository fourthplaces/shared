//! C83: `Spend::with_room`, the start check. It asks the one admission decision `reserve` makes, before any work, and says
//! what `pay` would say at every limit, and the check itself writes nothing: no hold, no row, not even the payer-day row a first `pay`
//! of a day creates. A daily-limit refusal under named work is then saved, and C101 is that law. The overshoot a started job may pass is B4's, and so is its check (C84): here the Spend `f` receives is the
//! Spend `with_room` was called on.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sqlx::Row;
use uuid::Uuid;

use crate::config::CancelCheck;
use crate::cost::CallCost;
use crate::engine::{Engine, Reserve, Route};
use crate::errors::{LedgerFault, Limit, Misuse, StartFailed};
use crate::fakes::{Op, Script};
use crate::ids::{AmbientPayer, AnyPayer, DayCap, SealReason, WorkKey};
use crate::reads::{Admission, Counted, Scope};
use crate::spend::Spend;

use super::fixture::{Fixture, Kind, Unit};
use super::kit::*;

pub(super) async fn c83(fx: &Fixture) {
    agrees_with_pay_at_every_limit(fx).await;
    writes_nothing_even_on_a_fresh_day(fx).await;
    says_why_it_could_not_say(fx).await;
    runs_the_job_once_and_hands_back_its_value(fx).await;
    an_unmetered_payer_has_no_limit_to_ask_about(fx).await;
}

/// The room every grid cell leaves at its one limit: a hold of `H` fits exactly, `H + 1` does not (C23: landing on a limit is
/// allowed).
const H: i64 = 100;

/// The start check as an organ calls it: the closure counts its runs and returns a value that says it ran.
async fn ask(spend: &Spend, micro: i64, ran: &Arc<AtomicUsize>) -> Result<u32, StartFailed> {
    let ran = ran.clone();
    spend
        .with_room(hold(micro), move |_job| async move {
            ran.fetch_add(1, Ordering::SeqCst);
            7_u32
        })
        .await
}

/// One limit with exactly `H` of room left, built fresh so the check and the reserve see the same ledger.
async fn with_headroom(fx: &Fixture, limit: Limit, under_a_cap: bool) -> (Route, Spend) {
    match (limit, under_a_cap) {
        (Limit::PayerDay, false) => {
            let p = fx.ambient_payer(DayCap::Limited(usd(1_000))).await;
            let route = Route::Ambient(p);
            admit(fx, &route, 1_000 - H).await;
            (route, fx.ambient_spend(p, CancelCheck::never()))
        }
        (Limit::PayerDay, true) => {
            let payer = fx.capped_payer(DayCap::Limited(usd(1_000))).await;
            let u = fx.unit_for(payer, usd(9_000), usd(9_000)).await;
            admit(fx, &u.route(), 1_000 - H).await;
            (u.route(), fx.unit_spend(&u))
        }
        (Limit::Allowance, _) => {
            // A nested cap is only made below the allowance's cap, so this unit's route is its root, which only the allowance bounds.
            let u = fx.unit(usd(1_000), usd(1_000_000)).await;
            assert_eq!(u.root, u.meter(), "the unit's route is a root cap");
            admit(fx, &u.route(), 1_000 - H).await;
            (u.route(), fx.unit_spend(&u))
        }
        (Limit::Meter, _) => {
            let u = fx.unit(usd(1_000_000), usd(1_000)).await;
            assert_ne!(u.root, u.meter(), "the unit's route is a nested cap");
            admit(fx, &u.route(), 1_000 - H).await;
            (u.route(), fx.unit_spend(&u))
        }
        (Limit::Overrun, _) => {
            // A call billed above its hold stops the meter: every later hold is refused, whatever its size.
            let u = fx.unit(usd(1_000_000), usd(1_000)).await;
            let x = admit(fx, &u.route(), 100).await;
            settle(fx, &x, stated(300)).await.must();
            (u.route(), fx.unit_spend(&u))
        }
    }
}

async fn agrees_with_pay_at_every_limit(fx: &Fixture) {
    // For each limit, at a hold just under, on and just over its room: `with_room` is Ok exactly when the engine's own
    // `reserve` admits the same hold, and a refusal is the same `Exhausted`, field for field. This is the check the design was
    // reviewed against ("a check that disagrees with `pay` on the same hold"): a start check built from reads would pass the
    // allowance and miss the payer's day.
    let cells = [
        (Limit::PayerDay, false),
        (Limit::PayerDay, true),
        (Limit::Allowance, false),
        (Limit::Meter, false),
        (Limit::Overrun, false),
    ];
    for (limit, under_a_cap) in cells {
        for h in [H - 1, H, H + 1] {
            let (route, spend) = with_headroom(fx, limit, under_a_cap).await;
            let ran = count();
            let asked = ask(&spend, h, &ran).await;
            let (_attempt, reserved) = reserve_raw(fx, &route, new_key(), hold(h)).await;
            let cell = format!("{limit:?} (under a cap: {under_a_cap}), hold {h}");
            match (asked, reserved.must_with(&cell)) {
                (Ok(7), Reserve::Admitted(_)) => {
                    assert!(
                        limit != Limit::Overrun && h <= H,
                        "{cell}: both said room where the limit is full"
                    );
                    assert_eq!(seen(&ran), 1, "{cell}: the job ran once");
                }
                (Err(StartFailed::OutOfMoney(by_check)), Reserve::Exhausted(by_pay)) => {
                    assert_eq!(by_check, by_pay, "{cell}: the two refusals differ");
                    assert_eq!(by_check.limit, limit, "{cell}");
                    assert!(limit == Limit::Overrun || h > H, "{cell}: refused with room left");
                    assert_eq!(by_check.asked, usd(h), "{cell}");
                    assert_eq!(seen(&ran), 0, "{cell}: the job was dropped uncalled");
                }
                (asked, reserved) => {
                    panic!("{cell}: with_room said {asked:?} and reserve said {reserved:?}")
                }
            }
        }
    }
}

/// Everything a check could have changed on a ledger that has `u`'s unit and `payer` on it.
#[derive(Debug, PartialEq, Eq)]
struct Held {
    reservation_rows: i64,
    payer_day_rows: i64,
    counters: Vec<Admission>,
}

async fn held(fx: &Fixture, u: &Unit, payer: crate::ids::Payer) -> Held {
    let (reservation_rows, payer_day_rows) = match fx.kind() {
        Kind::Fake => (
            i64::try_from(fx.fake().reservations().len()).must(),
            i64::try_from(fx.fake().payer_day_rows()).must(),
        ),
        Kind::Pg => {
            let pool = &fx.pg().pool;
            let count = |table: &'static str| async move {
                sqlx::query(&format!("SELECT count(*) FROM budget.{table}"))
                    .fetch_one(pool)
                    .await
                    .must()
                    .get::<i64, _>(0)
            };
            (count("reservation").await, count("payer_day").await)
        }
    };
    let mut counters = Vec::new();
    for of in [
        Counted::Allowance(u.aid),
        Counted::Meter(u.root),
        Counted::Meter(u.leaf),
    ] {
        counters.push(fx.ledger.admission_at(of).await.must());
    }
    counters.push(
        fx.ledger
            .admission(Scope::PayerDay {
                payer: AnyPayer::Capped(payer),
                day: today(fx),
            })
            .await
            .must(),
    );
    Held {
        reservation_rows,
        payer_day_rows,
        counters,
    }
}

async fn writes_nothing_even_on_a_fresh_day(fx: &Fixture) {
    // A first `pay` of a UTC day creates the payer's row for that day, a refusal included. The check must not: it asks on a day
    // the payer has never been charged on, at holds that fit and holds that do not, and the ledger is as it was, down to the
    // number of day rows (counted over the whole ledger: earlier cells of this check left their own). A check that called
    // `reserve`'s decision after `reserve`'s own setup would fail here.
    let payer = fx.capped_payer(DayCap::Limited(usd(10_000))).await;
    let u = fx.unit_for(payer, usd(9_000), usd(5_000)).await;
    let spend = fx.unit_spend(&u);
    admit(fx, &u.route(), 10).await;
    fx.clock.advance(Duration::from_secs(13 * 3_600));
    let before = held(fx, &u, payer).await;
    let ran = count();
    for (micro, fits) in [(1, true), (4_990, true), (4_991, false), (100_000, false)] {
        assert_eq!(ask(&spend, micro, &ran).await.is_ok(), fits, "hold {micro}");
    }
    assert_eq!(seen(&ran), 2, "the job ran for the two holds that fit");
    assert_eq!(held(fx, &u, payer).await, before, "the check changed the ledger");
    // The control: a real reserve on the same fresh day does create the day's row, so the equality above says something.
    admit(fx, &u.route(), 10).await;
    let after = held(fx, &u, payer).await;
    assert_eq!(after.payer_day_rows, before.payer_day_rows + 1);
    assert_eq!(after.reservation_rows, before.reservation_rows + 1);
}

fn stopped(r: Result<u32, StartFailed>) -> StartFailed {
    match r {
        Err(e) => e,
        Ok(v) => panic!("expected a refused start, the job ran and returned {v}"),
    }
}

async fn says_why_it_could_not_say(fx: &Fixture) {
    // A cap that ended is `Sealed`, with the reason it ended for, and it is not money.
    let sealed = fx.unit(usd(100_000), usd(100_000)).await;
    let spend = fx.unit_spend(&sealed);
    fx.engine.seal(sealed.root).await.must();
    let ran = count();
    assert!(matches!(
        stopped(ask(&spend, 1, &ran).await),
        StartFailed::Sealed {
            reason: SealReason::Finished
        }
    ));
    let swept = fx.unit(usd(100_000), usd(100_000)).await;
    fx.ledger.seal_swept(&swept.key).await.must();
    assert!(matches!(
        stopped(ask(&fx.unit_spend(&swept), 1, &ran).await),
        StartFailed::Sealed {
            reason: SealReason::Swept
        }
    ));
    // An ambient payer nobody declared is a bug in the caller, not a ledger fault and not money.
    let ghost = AmbientPayer::from_test_name(&format!("ghost-{}", Uuid::new_v4()));
    assert!(matches!(
        stopped(ask(&fx.ambient_spend(ghost, CancelCheck::never()), 1, &ran).await),
        StartFailed::Misuse(Misuse::UnknownPayer { .. })
    ));
    // A cap row that is not there is the ledger lying (budget opens every cap itself), as `reserve` says.
    let nometer = fx.cap_spend(WorkKey::from_test_name("never opened").meter());
    assert!(matches!(
        stopped(ask(&nometer, 1, &ran).await),
        StartFailed::Ledger(LedgerFault::Bug {
            table: Some("meter"),
            ..
        })
    ));
    // A ledger that cannot answer is never read as "there is room".
    let u = fx.unit(usd(100_000), usd(100_000)).await;
    let spend = fx.unit_spend(&u);
    fx.st.push(Script::FailNext {
        op: Op::RoomFor,
        fault: LedgerFault::Unavailable,
    });
    assert!(matches!(
        stopped(ask(&spend, 1, &ran).await),
        StartFailed::Ledger(LedgerFault::Unavailable)
    ));
    assert_eq!(seen(&ran), 0, "no refused start ran its job");
    assert_eq!(ask(&spend, 1, &ran).await.must(), 7, "the fault was one call's");
}

async fn runs_the_job_once_and_hands_back_its_value(fx: &Fixture) {
    // On room, `f` runs once, inline, and its value comes back untouched, an `Err` inside it included: a job that failed for its
    // own reasons started, and that is not the check's to turn into a refusal.
    let u = fx.unit(usd(100_000), usd(100_000)).await;
    let spend = fx.unit_spend(&u);
    let ran = count();
    let failed = {
        let ran = ran.clone();
        spend
            .with_room(hold(10), move |_job| async move {
                ran.fetch_add(1, Ordering::SeqCst);
                Err::<u32, &'static str>("its own")
            })
            .await
    };
    assert_eq!(failed.must(), Err("its own"));
    assert_eq!(seen(&ran), 1);
    // The Spend the job receives pays like the one asked: its call is counted on the same unit.
    let calls = count();
    let paid = {
        let calls = calls.clone();
        spend
            .with_room(hold(10), move |job| async move {
                job.pay(price(10), ok_with(CallCost::stated(usd(10)), &calls))
                    .await
                    .is_ok()
            })
            .await
    };
    assert!(paid.must(), "the job's own pay went through");
    assert_eq!(seen(&calls), 1);
    fx.flush().await;
    let counted = fx.ledger.admission_at(Counted::Meter(u.leaf)).await.must();
    assert_eq!(counted.counted.at_most(), usd(10));
}

async fn an_unmetered_payer_has_no_limit_to_ask_about(fx: &Fixture) {
    // An ambient payer on an Unmetered day has no limit at any level, so the check says room, at the largest hold there is.
    let ran = count();
    assert_eq!(ask(&fx.spend(), i64::MAX, &ran).await.must(), 7);
    assert_eq!(seen(&ran), 1);
}
