//! C82: `Spend::cancellable`. A switched-off Spend refuses every call it has not yet sent, for $0,
//! and lets the calls already out finish and be paid; the cap it belongs to still waits for them.
//! The switch adds no ledger statement of its own: it is the cancel poll `Spend` already had (C66),
//! with a flag the organ can set.

use std::fmt::Debug;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::Notify;
use tokio::task::JoinHandle;
use uuid::Uuid;

use crate::cap::{Allowance, Capped, Spent};
use crate::cost::CallCost;
use crate::errors::{PayError, Stopped};
use crate::ids::{AllowanceId, DayCap, PaidRef, WorkKey};
use crate::reads::{Charge, Counted, Scope, Sum};
use crate::spend::Spend;
use crate::usd::Usd;
use crate::util::lock;

use super::fixture::Fixture;
use super::kit::*;

pub(super) async fn c82(fx: &Fixture) {
    refused_before_it_is_sent(fx).await;
    a_call_already_out_finishes_and_is_paid(fx).await;
    the_cap_waits_for_a_switched_spends_calls(fx).await;
    the_parent_and_a_second_switch_are_unaffected(fx).await;
    the_parents_own_cancel_still_reaches_the_child(fx).await;
    twice_and_under_a_cap(fx).await;
}

// ---- helpers -----------------------------------------------------------------------------------

fn fresh_key() -> WorkKey {
    WorkKey::from(Uuid::new_v4())
}

fn fin(total: i64) -> Sum {
    Sum::Final {
        total: usd(total),
        listed: Usd::ZERO,
    }
}

/// An allowance handle over the scripted engine, with no attempt opened yet.
struct Rig {
    aid: AllowanceId,
    allowance: Allowance,
}

async fn rig(fx: &Fixture, cap: Usd) -> Rig {
    let payer = fx.capped_payer(DayCap::Unmetered).await;
    let akey = crate::fakes::test_allowance_key();
    let allowance = fx.allowance(payer, &akey, cap).await.must();
    Rig {
        aid: akey.allowance(),
        allowance,
    }
}

/// A call of `hold` that bills exactly `cost`, counting how often its closure ran.
async fn pay_one(
    spend: &Spend,
    hold: i64,
    cost: i64,
    ran: &Arc<AtomicUsize>,
) -> Result<(), PayError<F>> {
    spend
        .pay(price(hold), ok_with(CallCost::stated(usd(cost)), ran))
        .await
        .map(|_billed| ())
}

fn cancelled<T: Debug>(r: Result<T, PayError<F>>) {
    match r {
        Err(PayError::Stopped(Stopped::Cancelled)) => {}
        other => panic!("expected Stopped::Cancelled, got {other:?}"),
    }
}

/// A call that parks at its gate until released, counting its starts.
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

/// A gated paid call on its own task. A struct, not a bare `JoinHandle`, so a closure that returns
/// it does not "yield an awaitable".
struct Parked(JoinHandle<Result<PaidRef, PayError<F>>>);

impl Parked {
    async fn done(self) -> PaidRef {
        within("the parked call", self.0).await.must().must()
    }
}

fn spawn_gated(
    spend: &Spend,
    hold: i64,
    cost: i64,
    gate: &Arc<Notify>,
    runs: &Arc<AtomicUsize>,
) -> Parked {
    let (spend, gate, runs) = (spend.clone(), gate.clone(), runs.clone());
    Parked(tokio::spawn(async move {
        spend
            .pay(
                price(hold),
                gated(&gate, &runs, CallCost::stated(usd(cost))),
            )
            .await
            .map(|billed| billed.paid_ref)
    }))
}

async fn started(runs: &Arc<AtomicUsize>) {
    within("the call never started", async {
        while seen(runs) == 0 {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;
}

/// Opens the gate `ms` from now, from its own task: the caller keeps going meanwhile.
fn release_after(gate: &Arc<Notify>, ms: u64) {
    let gate = gate.clone();
    drop(tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        gate.notify_one();
    }));
}

async fn counted(fx: &Fixture, of: Counted) -> Usd {
    fx.ledger.admission_at(of).await.must().counted.at_most()
}

async fn no_drift(fx: &Fixture, of: Counted) {
    let drifts = fx.ledger.audit_at(of).await.must();
    assert!(drifts.is_empty(), "{of:?} drifted: {drifts:?}");
}

// ---- the checks --------------------------------------------------------------------------------

/// After `now()`, a call through the Spend and through a clone of it is `Stopped::Cancelled`, its
/// closure never runs, and the ledger holds a Voided row for each and counts nothing for them.
async fn refused_before_it_is_sent(fx: &Fixture) {
    let r = rig(fx, usd(1_000)).await;
    let key = fresh_key();
    let (before, after) = (count(), count());
    let Capped { cap_spent, .. } = r
        .allowance
        .with_work(&key, async |spend| {
            let (work, stop) = spend.cancellable();
            pay_one(&work, 10, 5, &before).await.must();
            stop.now();
            cancelled(pay_one(&work, 10, 5, &after).await);
            cancelled(pay_one(&work.clone(), 10, 5, &after).await);
        })
        .await
        .must();
    assert_eq!(seen(&before), 1, "a call before the switch is paid as ever");
    assert_eq!(seen(&after), 0, "a refused call's closure never runs");
    assert_eq!(cap_spent, Spent::Sealed(fin(5)));
    fx.flush().await;
    let rows = fx.ledger.spend(Scope::Cap(key)).await.must();
    assert_eq!(
        rows.parts().voided_calls,
        2,
        "one Voided row per refused call"
    );
    assert_eq!(counted(fx, Counted::Allowance(r.aid)).await, usd(5));
    no_drift(fx, Counted::Allowance(r.aid)).await;
}

/// A call parked in its gate when `now()` fires is already past the poll: it finishes and settles
/// at its stated cost. Budget does not abandon a call it has let out.
async fn a_call_already_out_finishes_and_is_paid(fx: &Fixture) {
    let r = rig(fx, usd(1_000)).await;
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let Capped { value: paid, .. } = r
        .allowance
        .with_work(&fresh_key(), async |spend| {
            let (work, stop) = spend.cancellable();
            let call = spawn_gated(&work, 100, 60, &gate, &runs);
            started(&runs).await;
            stop.now();
            gate.notify_one();
            call.done().await
        })
        .await
        .must();
    assert_eq!(charge(fx, paid.id()).await, Charge::Stated(usd(60)));
    assert_eq!(counted(fx, Counted::Allowance(r.aid)).await, usd(60));
    no_drift(fx, Counted::Allowance(r.aid)).await;
}

/// The switched Spend counts its calls at the cap it was made under, so the cap's end waits for a
/// call still out, even after the switch: released within the wait, the call is in the figure.
async fn the_cap_waits_for_a_switched_spends_calls(fx: &Fixture) {
    let r = rig(fx, usd(1_000)).await;
    let (gate, runs) = (Arc::new(Notify::new()), count());
    let Capped {
        value: call,
        cap_spent,
    } = r
        .allowance
        .with_work(&fresh_key(), async |spend| {
            let (work, stop) = spend.cancellable();
            let call = spawn_gated(&work, 100, 60, &gate, &runs);
            started(&runs).await;
            stop.now();
            release_after(&gate, 4);
            call
        })
        .await
        .must();
    assert_eq!(
        cap_spent,
        Spent::Sealed(fin(60)),
        "the seal waited for the call and read its settled cost"
    );
    call.done().await;
    no_drift(fx, Counted::Allowance(r.aid)).await;
}

/// A switch is the Spend's own: the Spend it came from keeps paying, and so does a second
/// `cancellable` of it.
async fn the_parent_and_a_second_switch_are_unaffected(fx: &Fixture) {
    let r = rig(fx, usd(1_000)).await;
    let (parent_ran, second_ran, first_ran) = (count(), count(), count());
    let Capped { cap_spent, .. } = r
        .allowance
        .with_work(&fresh_key(), async |spend| {
            let (first, stop_first) = spend.cancellable();
            let (second, _stop_second) = spend.cancellable();
            stop_first.now();
            cancelled(pay_one(&first, 10, 5, &first_ran).await);
            pay_one(&second, 10, 5, &second_ran).await.must();
            pay_one(&spend, 10, 5, &parent_ran).await.must();
        })
        .await
        .must();
    assert_eq!(
        (seen(&first_ran), seen(&second_ran), seen(&parent_ran)),
        (0, 1, 1)
    );
    assert_eq!(cap_spent, Spent::Sealed(fin(10)));
    assert_eq!(counted(fx, Counted::Allowance(r.aid)).await, usd(10));
    no_drift(fx, Counted::Allowance(r.aid)).await;
}

/// The parent's cancel is ORed into the child's, so a switch never un-cancels what its parent
/// already cancelled: a dropped `with_work` future cancels the Spends under it, and so does an
/// ambient Spend's own check.
async fn the_parents_own_cancel_still_reaches_the_child(fx: &Fixture) {
    let r = rig(fx, usd(1_000)).await;
    let slot: Arc<Mutex<Option<Spend>>> = Arc::default();
    let cut = tokio::time::timeout(
        Duration::from_millis(10),
        r.allowance.with_work(&fresh_key(), async |spend| {
            let (work, _stop) = spend.cancellable();
            *lock(&slot) = Some(work);
            std::future::pending::<()>().await;
        }),
    )
    .await;
    assert!(
        cut.is_err(),
        "the closure never returns: the timeout drops the future"
    );
    drop(cut);
    let kept = lock(&slot)
        .clone()
        .must_with("the closure ran and left its Spend");
    let ran = count();
    cancelled(pay_one(&kept, 10, 5, &ran).await);
    assert_eq!(seen(&ran), 0);

    let p = fx.ambient_payer(DayCap::Unmetered).await;
    let flag = Arc::new(AtomicBool::new(false));
    let ambient = fx.ambient_spend(p, cancel_flag(&flag));
    let (work, _stop) = ambient.cancellable();
    let ran = count();
    pay_one(&work, 10, 5, &ran).await.must();
    flag.store(true, Ordering::SeqCst);
    cancelled(pay_one(&work, 10, 5, &ran).await);
    assert_eq!(
        seen(&ran),
        1,
        "an ambient parent's cancel reaches its switched Spend"
    );
    fx.flush().await;
}

/// Switching off twice is the same as once, and a cap opened under a switched-off Spend stops
/// with it: the nested cap's cancel already chains its parent's.
async fn twice_and_under_a_cap(fx: &Fixture) {
    let r = rig(fx, usd(1_000)).await;
    let ran = count();
    let Capped { cap_spent, .. } = r
        .allowance
        .with_work(&fresh_key(), async |spend| {
            let (work, stop) = spend.cancellable();
            stop.now();
            stop.now();
            stop.clone().now();
            let sub = work
                .with_cap(usd(100), async |sub| {
                    cancelled(pay_one(&sub, 10, 5, &ran).await);
                })
                .await
                .must();
            assert_eq!(sub.cap_spent, Spent::Sealed(fin(0)));
        })
        .await
        .must();
    assert_eq!(cap_spent, Spent::Sealed(fin(0)));
    assert_eq!(seen(&ran), 0);
    assert_eq!(counted(fx, Counted::Allowance(r.aid)).await, Usd::ZERO);
    no_drift(fx, Counted::Allowance(r.aid)).await;
}
