//! Shared vocabulary of the checks: stub vendor types, engine-level helpers, number shorthands,
//! and `Must`, the one way a check unwraps (a failed expectation IS a failed check, and the
//! workspace lints keep `unwrap` and `expect` out of product code).

use std::fmt::Debug;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

use crate::config::CancelCheck;
use crate::cost::{CallCost, Effect, FailCost, Metered, MeteredErr, NotActedOn, Repeatable};
use crate::engine::{
    Actual, Attempt, Delivery, Ended, Engine, Weighed, NotSent, Reserve, Returned, Route, Settlement,
    Ticket,
};
use crate::ids::{Day, ReservationId};
use crate::reads::{Admission, Charge, Scope};
use crate::usd::{Hold, HoldKind, Usd};

use super::fixture::Fixture;

/// A cancel check that reads a flag the check keeps: true cancels.
pub(super) fn cancel_flag(flag: &Arc<std::sync::atomic::AtomicBool>) -> CancelCheck {
    let flag = flag.clone();
    CancelCheck::from_fn(move || flag.load(Ordering::SeqCst))
}

/// A literal that must not be zero, for a knob that is a `NonZeroU32`.
pub(super) const fn nz(n: u32) -> std::num::NonZeroU32 {
    match std::num::NonZeroU32::new(n) {
        Some(v) => v,
        None => panic!("nz: zero"),
    }
}

/// The one vendor proof the suite uses where a check needs a free error: a stub vendor's own
/// documented refusal. It is the only way to `FailCost`'s zero, and that is what C69 pins.
pub(super) const REFUSED_UNACTED: NotActedOn = NotActedOn::documented(
    "contract-suite stub vendor",
    "contract/kit.rs: a refusal that did nothing",
);

/// The family figure of a seal that was expected to read one.
pub(super) fn sum_of(read: crate::engine::SealedRead) -> crate::reads::Sum {
    match read {
        crate::engine::SealedRead::Sum(s) => s,
        crate::engine::SealedRead::Unsayable(f) => panic!("the seal's figure was unsayable: {f:?}"),
    }
}

/// A free error: the stub vendor's refusal, proven by `REFUSED_UNACTED`.
pub(super) fn free_err() -> FailCost {
    FailCost::not_acted_on(REFUSED_UNACTED)
}

/// Unwrap-by-failing-the-check for results and options.
pub(super) trait Must<T> {
    /// The value, or a failed check naming what was found instead.
    fn must(self) -> T;
    /// The same with a message that says what the check expected.
    fn must_with(self, what: &str) -> T;
}

impl<T, E: Debug> Must<T> for Result<T, E> {
    fn must(self) -> T {
        match self {
            Ok(v) => v,
            Err(e) => panic!("expected Ok, found Err({e:?})"),
        }
    }

    fn must_with(self, what: &str) -> T {
        match self {
            Ok(v) => v,
            Err(e) => panic!("{what}: found Err({e:?})"),
        }
    }
}

impl<T> Must<T> for Option<T> {
    fn must(self) -> T {
        match self {
            Some(v) => v,
            None => panic!("expected Some, found None"),
        }
    }

    fn must_with(self, what: &str) -> T {
        match self {
            Some(v) => v,
            None => panic!("{what}: found None"),
        }
    }
}

/// The error of a result that must be one.
pub(super) trait MustErr<E> {
    fn must_err(self) -> E;
}

impl<T: Debug, E> MustErr<E> for Result<T, E> {
    fn must_err(self) -> E {
        match self {
            Ok(v) => panic!("expected Err, found Ok({v:?})"),
            Err(e) => e,
        }
    }
}

/// A repeatable reply with a chosen cost.
#[derive(Debug, Clone, Copy)]
pub(super) struct R(pub CallCost);
impl Metered for R {
    type Kind = Repeatable;
    fn cost(&self) -> CallCost {
        self.0
    }
}

/// An effect reply with a chosen cost.
#[derive(Debug, Clone, Copy)]
pub(super) struct Eff(pub CallCost);
impl Metered for Eff {
    type Kind = Effect;
    fn cost(&self) -> CallCost {
        self.0
    }
}

/// An error with a chosen cost.
#[derive(Debug, Clone, Copy)]
pub(super) struct F(pub FailCost);
impl MeteredErr for F {
    fn cost(&self) -> FailCost {
        self.0
    }
}

/// A key for `pay_once`, standing in for the one an organ's row has held since birth. The suite
/// plays that row, so it mints in this one helper and never in the function that spends (the
/// `organ-check` mint rule reads a function body, and a helper's mint is its stated residual).
pub(super) fn new_key() -> ReservationId {
    ReservationId::for_new_row()
}

/// `n` micro-dollars.
pub(super) fn usd(n: i64) -> Usd {
    Usd::from_col(n).must_with("a non-negative amount")
}

pub(super) fn hold(n: i64) -> Hold {
    Hold::from_row(usd(n), HoldKind::Flat).must_with("non-zero")
}

pub(super) fn price(n: i64) -> crate::usd::Price {
    crate::usd::Price::new(usd(n)).must_with("non-zero")
}

/// A closure for `pay`/`pay_once` that returns `Ok(R(cost))` and counts its invocations.
pub(super) fn ok_with(
    cost: CallCost,
    n: &Arc<AtomicUsize>,
) -> impl FnOnce() -> std::future::Ready<Result<R, F>> + Send + 'static {
    let n = n.clone();
    move || {
        n.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(R(cost)))
    }
}

pub(super) fn eff_with(
    cost: CallCost,
    n: &Arc<AtomicUsize>,
) -> impl FnOnce() -> std::future::Ready<Result<Eff, F>> + Send + 'static {
    let n = n.clone();
    move || {
        n.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Ok(Eff(cost)))
    }
}

pub(super) fn err_with(
    cost: FailCost,
    n: &Arc<AtomicUsize>,
) -> impl FnOnce() -> std::future::Ready<Result<Eff, F>> + Send + 'static {
    let n = n.clone();
    move || {
        n.fetch_add(1, Ordering::SeqCst);
        std::future::ready(Err(F(cost)))
    }
}

pub(super) fn count() -> Arc<AtomicUsize> {
    Arc::new(AtomicUsize::new(0))
}

pub(super) fn seen(n: &Arc<AtomicUsize>) -> usize {
    n.load(Ordering::SeqCst)
}

/// An admitted engine-level reservation: the ticket and the attempt that wrote it.
pub(super) struct Res {
    pub id: ReservationId,
    pub attempt: Attempt,
    pub ticket: Ticket,
    pub hold: Hold,
}

impl Res {
    pub(super) fn proof(&self) -> NotSent {
        NotSent::by_attempt(&self.attempt)
    }
}

/// Reserves `micro` on `route` at the engine and panics unless it is admitted.
pub(super) async fn admit(fx: &Fixture, route: &Route, micro: i64) -> Res {
    admit_with(fx, route, ReservationId::for_new_row(), hold(micro)).await
}

pub(super) async fn admit_with(fx: &Fixture, route: &Route, id: ReservationId, hold: Hold) -> Res {
    let attempt = Attempt::new();
    match fx
        .engine
        .reserve(id, hold, route, &attempt, Weighed::AtTheLimit, None)
        .await
    {
        Ok(Reserve::Admitted(a)) => Res {
            id,
            attempt,
            ticket: a.ticket,
            hold,
        },
        other => panic!("expected the reserve to be admitted, got {other:?}"),
    }
}

pub(super) async fn reserve_raw(
    fx: &Fixture,
    route: &Route,
    id: ReservationId,
    hold: Hold,
) -> (Attempt, Result<Reserve, crate::engine::ReserveError>) {
    let attempt = Attempt::new();
    let r = fx
        .engine
        .reserve(id, hold, route, &attempt, Weighed::AtTheLimit, None)
        .await;
    (attempt, r)
}

pub(super) fn stated(cost: i64) -> Actual {
    Actual::Stated {
        cost: usd(cost),
        listed: false,
        delivery: Delivery::Received,
        returned: Returned::Ok,
    }
}

pub(super) fn stated_as(cost: i64, delivery: Delivery, returned: Returned, listed: bool) -> Actual {
    Actual::Stated {
        cost: usd(cost),
        listed,
        delivery,
        returned,
    }
}

pub(super) fn unknown(returned: Option<Returned>) -> Actual {
    Actual::Unknown {
        ended: returned.map_or(Ended::Lost, Ended::Returned),
    }
}

pub(super) async fn settle(
    fx: &Fixture,
    r: &Res,
    a: Actual,
) -> Result<Settlement, crate::engine::SettleError> {
    fx.engine.settle(&r.ticket, a).await
}

/// The charge of a row. A `pay` returns before its settle lands, so this waits (briefly) for
/// the outbox and any in-flight close first; a deliberately parked call is simply not waited for.
pub(super) async fn charge(fx: &Fixture, id: ReservationId) -> Charge {
    // A deliberately parked call is not waited for past this: its row is read as it stands.
    match fx.hub.flush(fx.settle_wait()).await {
        Ok(()) | Err(_) => {}
    }
    let costs = fx.ledger.cost_of(&[id]).await.must_with("cost_of");
    match costs.first() {
        Some(Some(c)) => *c,
        _ => panic!("{id:?} is not on the ledger"),
    }
}

pub(super) fn today(fx: &Fixture) -> Day {
    Day::of(fx.clock.now())
}

pub(super) async fn counted_day(fx: &Fixture, p: crate::ids::AmbientPayer) -> Admission {
    fx.ledger
        .admission(Scope::PayerDay {
            payer: p.into(),
            day: today(fx),
        })
        .await
        .must_with("admission")
}

/// Runs a future that must finish; names what hung.
pub(super) async fn within<T>(what: &str, f: impl Future<Output = T>) -> T {
    match tokio::time::timeout(std::time::Duration::from_secs(20), f).await {
        Ok(v) => v,
        Err(_) => panic!("{what} hung"),
    }
}
