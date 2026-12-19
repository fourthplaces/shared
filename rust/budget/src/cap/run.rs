//! The engine-driven half of the cap lifecycle: `Allowance` and `Allowance::with_work`, the nested
//! `Spend::with_cap`'s body, the one runner they share, named `Work`, and the app's `CapLedger` door. It exists
//! only where an engine does (feature `pg` or `fakes`); the organ build has no engine to open a
//! cap on (see `spend`).

use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use async_trait::async_trait;

use super::{Capped, Spent};
use crate::authority::Authority;
use crate::config::CancelCheck;
use crate::engine::{Engine, Route, SealedRead};
use crate::errors::{AllowanceError, CapError, Exhausted, LedgerFault, NestError, WorkError};
use crate::hub::{CapCount, Hub};
use crate::ids::{AllowanceId, AllowanceKey, MeterId, Payer, WorkKey};
use crate::reads::Sum;
use crate::spend::{Admit, Spend};
use crate::usd::Usd;

/// A handle on one allowance: Clone, Send, Sync, holds the ledger. It is spent through `with_work`, whose cap ends
/// with its closure, or through `work`, whose cap outlives any one worker.
#[derive(Clone)]
pub struct Allowance {
    engine: Arc<dyn Engine>,
    hub: Arc<Hub>,
    id: AllowanceId,
}

impl fmt::Debug for Allowance {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Allowance(..)")
    }
}

impl Allowance {
    pub(crate) fn new(engine: Arc<dyn Engine>, hub: Arc<Hub>, id: AllowanceId) -> Allowance {
        Allowance { engine, hub, id }
    }

    /// Named `with_work`, not `with_cap`: it takes no amount (the allowance is the bound), while
    /// `Spend::with_cap(amount, f)` does, and one name for both read as the same call.
    ///
    /// Opens the root cap `key` under this allowance (ONE autocommit statement, no app closure
    /// inside it), runs `f(spend)` inline on the caller's task, waits up to `seal_wait` for the
    /// calls this cap's Spends began, seals under the cap's locks and reads the `Sum` in the same
    /// transaction. `f` runs whatever the key's history says only if the key is fresh:
    /// `KeyInUse` (open), `Sealed` (ended).
    ///
    /// A PANIC in `f`, or dropping this future, does NOT seal: the key stays open, holds stay
    /// counted at their bound, Spends handed out are refused `Stopped::Cancelled` from the drop on,
    /// and the app's sweep seals it `Swept`.
    pub async fn with_work<R, Fut>(
        &self,
        key: &WorkKey,
        f: impl FnOnce(Spend) -> Fut,
    ) -> Result<Capped<R>, CapError>
    where
        Fut: Future<Output = R> + Send,
    {
        let meter = self.engine.open_cap(self.id, key).await?;
        // An allowance holds no Spend, so no job's overshoot reaches it: a root cap is weighed at its limits.
        let from = Inherited {
            above: Vec::new(),
            parent_cancel: None,
            admit: Admit::Plain,
            authority: None,
        };
        Ok(run_capped(&self.engine, &self.hub, meter, from, f).await)
    }

    /// Attaches to the named work `key` under this allowance, creating it the first time, as `authority`'s worker.
    /// Unlike `with_work`, a key is not one attempt: the caller saves it, and each worker that recovers the work
    /// comes back to the same scope with the same spent and held amounts.
    ///
    /// Refused without changing anything: a key a callback holds (`HeldByCallback`), a key of another allowance
    /// (`OtherOwner`), a worker who may not act (`Authority`). Closed work is still found, so its close can be
    /// repeated and read; it stays closed, and every purchase through it is `Stopped::Sealed`.
    pub async fn work(&self, key: &WorkKey, authority: Authority) -> Result<Work, WorkError> {
        let meter = self.engine.open_work(self.id, key, &authority).await?;
        Ok(Work::on(self.engine.clone(), self.hub.clone(), meter, authority, Vec::new()))
    }
}

/// One scope of named work, as seen by one worker: the root `Allowance::work` found, or a child `Work::cap` found.
/// Dropping it closes nothing, because the scope outlives this worker. Only the app's lifecycle code holds one: a
/// paid library takes the `Spend` from `spend`, as it does from a callback.
pub struct Work {
    engine: Arc<dyn Engine>,
    hub: Arc<Hub>,
    meter: MeterId,
    authority: Authority,
    /// Calls through this handle and the children made from it, so `close` can wait for them. Calls through any other
    /// handle, in this process or another, cannot be seen from here, and a `Sum::Open` says so.
    own: Arc<CapCount>,
    /// This scope's count and every count above it: a call is waited for by every level it went through.
    counts: Vec<Arc<CapCount>>,
}

impl fmt::Debug for Work {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Work(..)")
    }
}

/// A named reservation for research performed by a separate service.
pub struct Purchase {
    engine: Arc<dyn Engine>,
    ticket: crate::engine::Ticket,
}

#[derive(Debug, thiserror::Error)]
pub enum PurchaseError {
    #[error("purchase exceeds its allowance: {0:?}")]
    Exhausted(Exhausted),
    #[error("the work has ended: {0:?}")]
    Sealed(crate::SealReason),
    #[error(transparent)]
    Authority(#[from] crate::errors::AuthorityFailed),
    #[error(transparent)]
    Misuse(#[from] crate::errors::Misuse),
    #[error("purchase {0:?} was reserved on different terms or voided")]
    TermsChanged(crate::ReservationId),
    #[error("purchase {id:?} already settled at {charged}, received {received}")]
    CostChanged { id: crate::ReservationId, charged: Usd, received: Usd },
    #[error("purchase {0:?} does not exist")]
    Unknown(crate::ReservationId),
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
}

impl Purchase {
    /// Record the service's measured non-zero bill on its original reservation. Repeating the same bill is safe.
    /// A verified `$0` settlement goes through `settle_free()` so a defaulted `Usd::ZERO` can never clear a hold silently.
    pub async fn settle(&self, cost: crate::Price) -> Result<(), PurchaseError> {
        self.record(cost.usd(), crate::engine::Returned::Ok).await
    }

    /// Record a verified zero-cost settlement for an accepted purchase whose final bill was genuinely `$0`.
    pub async fn settle_free(&self) -> Result<(), PurchaseError> {
        self.record(Usd::ZERO, crate::engine::Returned::Ok).await
    }

    /// The service answered that it accepted no work and charged nothing.
    pub async fn declined(&self) -> Result<(), PurchaseError> {
        self.record(Usd::ZERO, crate::engine::Returned::Err).await
    }

    async fn record(&self, cost: Usd, returned: crate::engine::Returned) -> Result<(), PurchaseError> {
        use crate::engine::{Actual, Delivery, SettleError};
        let actual = Actual::Stated { cost, listed: false, delivery: Delivery::Received, returned };
        self.engine.settle(&self.ticket, actual).await.map(|_| ()).map_err(|error| match error {
            SettleError::UnknownReservation(id) => PurchaseError::Unknown(id),
            SettleError::Conflict {reservation, charged, ..} => PurchaseError::CostChanged { id: reservation, charged, received: cost },
            SettleError::Ledger(fault) => PurchaseError::Ledger(fault),
        })
    }
}

impl Work {
    /// Reserve once before dispatch. The service must use this same key on every submission.
    pub async fn reserve_purchase(&self, id: crate::ReservationId, ceiling: crate::Price) -> Result<Purchase, PurchaseError> {
        use crate::engine::{Attempt, Reserve, ReserveError, Ticket, Weighed};
        use crate::reads::Charge;
        let hold = crate::Hold::purchase(ceiling);
        let _ = self
            .hub
            .wait_for_overrun_settle(
                Route::Cap(self.meter),
                &self.counts,
                &CancelCheck::never(),
            )
            .await;
        let outcome = self.engine.reserve(id, hold, &Route::Cap(self.meter), &Attempt::new(), Weighed::AtTheLimit, Some(&self.authority)).await.map_err(|error| match error {
            ReserveError::Misuse(reason) => PurchaseError::Misuse(reason),
            ReserveError::Ledger(fault) => PurchaseError::Ledger(fault),
        })?;
        let ticket = match outcome {
            Reserve::Admitted(row) => row.ticket,
            Reserve::Replayed(row) if row.hold == Some(hold) && matches!(row.charge, Charge::Held(_) | Charge::Unknown{..} | Charge::Stated(_)) => Ticket { paid_ref: row.paid_ref },
            Reserve::Replayed(_) => return Err(PurchaseError::TermsChanged(id)),
            Reserve::Exhausted(reason) => return Err(PurchaseError::Exhausted(reason)),
            Reserve::Sealed(reason) => return Err(PurchaseError::Sealed(reason)),
            Reserve::NoAuthority(reason) => return Err(PurchaseError::Authority(reason)),
        };
        Ok(Purchase { engine: self.engine.clone(), ticket })
    }

    fn on(
        engine: Arc<dyn Engine>,
        hub: Arc<Hub>,
        meter: MeterId,
        authority: Authority,
        mut counts: Vec<Arc<CapCount>>,
    ) -> Work {
        let own = Arc::new(CapCount::for_meter(meter));
        counts.push(own.clone());
        Work {
            engine,
            hub,
            meter,
            authority,
            own,
            counts,
        }
    }

    /// The child `key` of this scope, created the first time with `original_limit`. The caller saves the limit once:
    /// the same key and amount come back to the same child, with what it has already spent counted against it, so a
    /// recovered phase never gets fresh room. Another amount is `NumbersChanged`, even once the child has closed.
    /// A new child under a closed scope is `Sealed`. At most three levels deep, counted with callback caps.
    pub async fn cap(&self, key: &WorkKey, original_limit: Usd) -> Result<Work, WorkError> {
        let meter = self
            .engine
            .open_named_cap(self.meter, key, original_limit, &self.authority)
            .await?;
        Ok(Work::on(
            self.engine.clone(),
            self.hub.clone(),
            meter,
            self.authority.clone(),
            self.counts.clone(),
        ))
    }

    /// A Spend through this scope. Each new purchase checks this worker's authority in the same atomic step as its
    /// reservation, so a replaced worker's Spend buys nothing more. A call already admitted finishes and its
    /// receipt is recorded: no ownership check stands in front of a settlement.
    pub fn spend(&self) -> Spend {
        Spend::under(
            self.engine.clone(),
            Route::Cap(self.meter),
            CancelCheck::never(),
            self.hub.clone(),
            self.counts.clone(),
            Admit::Plain,
            Some(self.authority.clone()),
        )
    }

    /// Every reservation under this work and its children, in creation time and ID order.
    /// Open and closed work are readable. A reservation can still be held, voided or replayed.
    pub async fn reservation_ids(&self) -> Result<Vec<crate::ReservationId>, LedgerFault> {
        self.engine.reservation_ids(self.meter).await?
            .ok_or_else(|| crate::errors::corrupt(crate::errors::Table::Meter))
    }

    /// The first daily-limit refusal saved for this work: what a recovering worker reads when a library came back with only a
    /// coarse answer. Any scope answers for the whole family, and a closed scope or a replaced worker still reads it. This is
    /// history, not a room check: it never says whether a call would fit now. `None` means nothing was saved when this read ran,
    /// not that nothing will be: a worker still running can save one after it.
    pub async fn daily_limit_refusal(&self) -> Result<Option<Exhausted>, LedgerFault> {
        self.engine.daily_limit_refusal(self.meter).await
    }

    /// Closes this scope and everything below it, under this worker's authority, and reads what they spent. Waits
    /// up to `seal_wait` for calls through this handle and its children. Closing again is safe and reads the sum as it stands then, so a
    /// late receipt can change it. A `Sum::Open` means costs are still in flight or unknown, including through other
    /// handles: closing stops new purchases, and does not prove that every bill has arrived.
    ///
    /// There is no outbox behind this call: after `WorkError::Ledger` the close may or may not have happened, so ask again,
    /// from a worker that still owns the work.
    pub async fn close(&self) -> Result<Sum, WorkError> {
        let left = self.own.quiesce(self.hub.seal_wait()).await;
        if left > 0 {
            tracing::warn!(
                meter = %self.meter.uuid(),
                in_flight_left = left,
                "calls through this handle are still in flight as it asks to close"
            );
        }
        match self.engine.close_work(self.meter, &self.authority).await? {
            SealedRead::Sum(sum) => Ok(sum),
            SealedRead::Unsayable(fault) => Err(WorkError::Ledger(fault)),
        }
    }
}

impl Spend {
    /// The body of `Spend::with_cap`.
    pub(super) async fn nested<R, Fut>(
        &self,
        cap: Usd,
        f: impl FnOnce(Spend) -> Fut,
    ) -> Result<Capped<R>, NestError>
    where
        Fut: Future<Output = R> + Send,
    {
        let Route::Cap(parent) = self.route() else {
            return Err(NestError::NotUnderCap);
        };
        let child = self.engine().open_nested(parent, cap, self.authority()).await?;
        let day_refusal = self.day_refusal.clone();
        let from = Inherited {
            above: self.caps().to_vec(),
            parent_cancel: Some(self.cancel().clone()),
            admit: self.admit().clone(),
            authority: self.authority().cloned(),
        };
        Ok(run_capped(
            self.engine(),
            self.hub(),
            child,
            from,
            move |mut sub| {
                sub.day_refusal = day_refusal;
                f(sub)
            },
        )
        .await)
    }
}

/// Sets the cap's cancel flag when the closure's future is dropped or panics before it returned;
/// it calls NOTHING on the ledger (it cannot await), so a cancelled attempt is ended by the app's
/// sweep, never by a drop.
struct CapGuard {
    cancel: Arc<AtomicBool>,
    notify: Arc<tokio::sync::Notify>,
    hub: Arc<Hub>,
    armed: bool,
}

impl Drop for CapGuard {
    fn drop(&mut self) {
        if self.armed {
            self.cancel.store(true, Ordering::SeqCst);
            self.notify.notify_waiters();
            self.hub.wake_all_route_waiters();
        }
    }
}

/// What a cap's closure gets from where it was opened. `above`: the caps this one nests under (their counts, so a
/// nested call is waited for by every ancestor too); `parent_cancel`: the enclosing Spend's check,
/// so cancelling the attempt cancels its sub-caps; `admit`: how the enclosing Spend is weighed, so a cap opened inside a started
/// job keeps the job's overshoot; `authority`: the worker of a named-work Spend, so its sub-caps buy under the same check.
struct Inherited {
    above: Vec<Arc<CapCount>>,
    parent_cancel: Option<CancelCheck>,
    admit: Admit,
    authority: Option<Authority>,
}

/// The body `Allowance::with_work` and `Spend::with_cap` share. The seal at its end checks no authority even under
/// named work: it closes only the unnamed child this closure alone holds, and leaves the named parent open.
async fn run_capped<R, Fut>(
    engine: &Arc<dyn Engine>,
    hub: &Arc<Hub>,
    meter: MeterId,
    from: Inherited,
    f: impl FnOnce(Spend) -> Fut,
) -> Capped<R>
where
    Fut: Future<Output = R> + Send,
{
    let count = Arc::new(CapCount::for_meter(meter));
    let mut counts = from.above;
    counts.push(count.clone());
    let own = Arc::new(AtomicBool::new(false));
    let notify = Arc::new(tokio::sync::Notify::new());
    let cancel = CancelCheck::flagged(own.clone(), notify.clone(), from.parent_cancel);
    let spend = Spend::under(
        engine.clone(),
        Route::Cap(meter),
        cancel,
        hub.clone(),
        counts,
        from.admit,
        from.authority,
    );
    let mut guard = CapGuard {
        cancel: own,
        notify,
        hub: hub.clone(),
        armed: true,
    };
    let value = f(spend).await;
    // Disarmed only once the seal has answered or been handed to the outbox: a future dropped during
    // the in-flight wait or the seal still cancels the Spends the app holds.
    let left = count.quiesce(hub.seal_wait()).await;
    if left > 0 {
        tracing::warn!(
            meter = %meter.uuid(),
            in_flight_left = left,
            "calls are still in flight as a cap asks to seal"
        );
    }
    let spent = match engine.seal(meter).await {
        Ok(SealedRead::Sum(sum)) => Spent::Sealed(sum),
        // Sealed, and nothing to retry: the figure itself is what cannot be said.
        Ok(SealedRead::Unsayable(fault)) => Spent::Unread { fault },
        Err(fault) if fault.is_bug() => {
            tracing::error!(
                meter = %meter.uuid(),
                ?fault,
                "seal answered with a bug fault; stopped, never retried, the sweep seals the meter"
            );
            Spent::Unread { fault }
        }
        Err(fault) => {
            if hub.submit_seal(engine.clone(), meter).is_err() {
                tracing::error!(
                    meter = %meter.uuid(),
                    "outbox is gone: the cap stays open for the sweep"
                );
            }
            Spent::Unread { fault }
        }
    };
    guard.armed = false;
    Capped {
        value,
        cap_spent: spent,
    }
}

/// The ONE way to a capped payer's money. Implemented by `PgLedger` and `FakeLedger` with this one
/// signature (a test is generic over `L: CapLedger`).
#[async_trait]
pub trait CapLedger {
    /// Opens the allowance `key` for `payer` with the OPENING `cap`, in ONE statement. The first
    /// call inserts it; every later call with the same payer and the same opening cap is Ok and
    /// the SAME allowance (later grants never count, and a repeat call never changes the cap).
    /// Another payer is `OwnerMismatch`; another opening cap `NumbersChanged` (the FIRST cap
    /// stands; raise money with `Admin::grant`); a payer never created `UnknownPayer`.
    async fn allowance(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        cap: Usd,
    ) -> Result<Allowance, AllowanceError>;

    /// Opens a soft allocation `key` for `payer` with the OPENING `amount`. A soft allocation is a
    /// target, not a hard stop: `pay`/`pay_once` succeed past it. The first call inserts it; every
    /// later call with the same payer and the same opening amount is Ok. A key already opened as a
    /// hard allowance is `ModeConflict { existing_soft: false }` (and vice versa).
    async fn allocation(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
    ) -> Result<Allowance, AllowanceError>;
}

// The app holds its ledger as an `Arc`; without this, `Arc<PgLedger>` is not a `CapLedger` and the
// first call site needs a `&*ledger` the docs never mention.
#[async_trait]
impl<L: CapLedger + Send + Sync + ?Sized> CapLedger for Arc<L> {
    async fn allowance(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        cap: Usd,
    ) -> Result<Allowance, AllowanceError> {
        (**self).allowance(payer, key, cap).await
    }

    async fn allocation(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
    ) -> Result<Allowance, AllowanceError> {
        (**self).allocation(payer, key, amount).await
    }
}
