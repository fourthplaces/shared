//! The engine-driven half of `Spend`: the spawned task that carries one paid call (DETAIL, Engine,
//! steps 1-5: reserve, cancel poll, dispatch inside a drop-safe guard, deliver with an ack,
//! settle). It exists only where an engine does (feature `pg` or `fakes`); a build with neither is
//! the organ build, where no `Spend` can be made, so none of this can run.

use std::any::Any;
use std::future::Future;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use futures_util::FutureExt;
use tokio::sync::oneshot;
use tracing::Instrument;

use super::{Admit, Cancel, Spend, SpendInner};
use crate::authority::Authority;
use crate::config::CancelCheck;
use crate::cost::{
    Billed, CostKind, ErrCost, Metered, MeteredErr, Once, Prior, Skipped, Undecided,
};
use crate::engine::{
    Actual, Attempt, Delivery, Ended, Engine, Fit, Weighed, NotSent, PendingClose, Replay, Reserve,
    ReserveError, Returned, Route, SettleError, Ticket,
};
use crate::errors::{
    corrupt, Exhausted, LedgerFault, Limit, Misuse, PayError, StartFailed, Stopped, Table,
};
use crate::hub::{ActiveHold, CapCount, Hub, InFlight, WaitOutcome};
use crate::ids::{PaidRef, ReservationId};
use crate::reads::Charge;
use crate::span::Span;
use crate::usd::{Hold, Usd};
use crate::util::sent_or_gone;

/// What the task tells the caller.
enum Outcome<T, E> {
    Sent { value: T, paid_ref: PaidRef },
    Call { error: E, paid_ref: PaidRef },
    Skipped(Skipped),
    OutOfMoney(Exhausted),
    Stopped(Stopped),
    Panicked(Box<dyn Any + Send>),
}

/// The caller's proof it took the outcome: a shared flag (readable by the guard's `Drop`, so an
/// abort cannot misread "taken" as "dropped") and a wake-up for the task.
struct Ack {
    flag: Arc<AtomicBool>,
    wake: oneshot::Sender<()>,
}

impl Ack {
    fn pair() -> (Ack, (Arc<AtomicBool>, oneshot::Receiver<()>)) {
        let flag = Arc::new(AtomicBool::new(false));
        let (wake, rx) = oneshot::channel();
        (
            Ack {
                flag: flag.clone(),
                wake,
            },
            (flag, rx),
        )
    }

    fn send(self) {
        self.flag.store(true, Ordering::SeqCst);
        // A task that is already gone has nothing left to wake; the flag carries the answer.
        sent_or_gone(self.wake.send(()));
    }
}

/// An outcome plus the ack the caller sends the instant it has taken it.
struct Delivered<T, E> {
    outcome: Outcome<T, E>,
    ack: Ack,
}
impl Spend {
    pub(crate) fn new(
        engine: Arc<dyn Engine>,
        route: Route,
        cancel: CancelCheck,
        hub: Arc<Hub>,
        caps: Vec<Arc<CapCount>>,
        admit: Admit,
    ) -> Spend {
        Spend::under(engine, route, cancel, hub, caps, admit, None)
    }

    /// `new`, for a Spend bound to a worker when `authority` is some.
    pub(crate) fn under(
        engine: Arc<dyn Engine>,
        route: Route,
        cancel: CancelCheck,
        hub: Arc<Hub>,
        caps: Vec<Arc<CapCount>>,
        admit: Admit,
        authority: Option<Authority>,
    ) -> Spend {
        Spend {
            day_refusal: Arc::new(std::sync::Mutex::new(None)),
            inner: Arc::new(SpendInner {
                engine,
                route,
                cancel,
                hub,
                caps,
                admit,
                authority,
            }),
        }
    }

    pub(crate) fn authority(&self) -> Option<&Authority> {
        self.inner.authority.as_ref()
    }

    pub(crate) fn engine(&self) -> &Arc<dyn Engine> {
        &self.inner.engine
    }

    pub(crate) fn route(&self) -> Route {
        self.inner.route
    }

    pub(crate) fn cancel(&self) -> &CancelCheck {
        &self.inner.cancel
    }

    pub(crate) fn hub(&self) -> &Arc<Hub> {
        &self.inner.hub
    }

    pub(crate) fn caps(&self) -> &[Arc<CapCount>] {
        &self.inner.caps
    }

    pub(crate) fn admit(&self) -> &Admit {
        &self.inner.admit
    }

    /// The same engine, route, hub and cap counts under another cancel check and another way of being weighed: the one way a
    /// Spend is copied with something changed, so a field added to `SpendInner` is carried by every copy or by none. A copy that
    /// changes only the cancel check passes `self.admit().clone()`.
    fn derive(&self, cancel: CancelCheck, admit: Admit) -> Spend {
        let inner = &self.inner;
        let mut derived = Spend::under(
            inner.engine.clone(),
            inner.route,
            cancel,
            inner.hub.clone(),
            inner.caps.clone(),
            admit,
            inner.authority.clone(),
        );
        derived.day_refusal = self.day_refusal.clone();
        derived
    }

    /// The body of `Spend::cancellable`. The parent's check is read too, so a switch only adds a
    /// way to stop: it never un-cancels what the parent (a dropped `with_work`, an ambient Spend's
    /// own check) has already cancelled.
    pub(super) fn switched(&self) -> (Spend, Cancel) {
        let off = Arc::new(AtomicBool::new(false));
        let notify = Arc::new(tokio::sync::Notify::new());
        let cancel = CancelCheck::flagged(off.clone(), notify.clone(), Some(self.cancel().clone()));
        (
            self.derive(cancel, self.admit().clone()),
            Cancel {
                off,
                notify,
                hub: self.inner.hub.clone(),
            },
        )
    }

    /// The body of `Spend::with_room`.
    pub(super) async fn started<R, Fut>(
        &self,
        hold: Hold,
        f: impl FnOnce(Spend) -> Fut,
    ) -> Result<R, StartFailed>
    where
        Fut: Future<Output = R> + Send,
    {
        match self.engine().room_for(hold, &self.route()).await {
            Ok(Fit::Room) => {
                let live = Arc::new(AtomicBool::new(true));
                // Held across the closure's whole future, so a return, a panic and a drop all end the job's overshoot.
                let _lent = Lent(live.clone());
                let admit = Admit::Started {
                    most: self.hub().overshoot(),
                    live,
                };
                Ok(f(self.derive(self.cancel().clone(), admit)).await)
            }
            Ok(Fit::Exhausted(e)) => {
                match keep_refusal(&**self.engine(), self.route(), self.authority(), &self.day_refusal, e).await {
                    Ok(()) => Err(StartFailed::OutOfMoney(e)),
                    Err(fault) => Err(StartFailed::Ledger(fault)),
                }
            },
            Ok(Fit::Sealed(reason)) => Err(StartFailed::Sealed { reason }),
            Err(ReserveError::Misuse(m)) => Err(StartFailed::Misuse(m)),
            Err(ReserveError::Ledger(fault)) => Err(StartFailed::Ledger(fault)),
        }
    }

    pub(super) async fn run<T, E, F, Fut>(
        &self,
        key: Option<ReservationId>,
        hold: Hold,
        call: F,
    ) -> Result<Once<T>, PayError<E>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: Metered + Send + 'static,
        E: MeteredErr + Send + 'static,
    {
        let id = key.unwrap_or_else(ReservationId::mint);
        let inner = &self.inner;
        // Registered BEFORE the spawn: a `flush` that observes after this poll sees the call.
        let inflight = InFlight::begin(&inner.hub, &inner.caps);
        let (tx, rx) = oneshot::channel::<Delivered<T, E>>();
        let ctx = TaskCtx {
            day_refusal: self.day_refusal.clone(),
            engine: inner.engine.clone(),
            route: inner.route,
            cancel: inner.cancel.clone(),
            hub: inner.hub.clone(),
            id,
            hold,
            // Read when the call begins: a call that began inside a job keeps the job's overshoot even if the job ends before its
            // reserve runs.
            weighed: inner.admit.weighed(),
            authority: inner.authority.clone(),
            inflight,
            tx,
        };
        let span = tracing::info_span!(
            Span::Pay.name(),
            keyed = key.is_some(),
            reserve_ms = tracing::field::Empty,
            settle_lag_ms = tracing::field::Empty,
        );
        tokio::runtime::Handle::current().spawn(task_body(ctx, call).instrument(span));

        let delivered = match rx.await {
            Ok(d) => d,
            Err(_) => return Err(PayError::Stopped(Stopped::TaskLost { id: id.uuid() })),
        };
        // No await between taking the value and acking it: that is what "received" means.
        let Delivered { outcome, ack } = delivered;
        ack.send();
        match outcome {
            Outcome::Sent { value, paid_ref } => Ok(Once::Sent(Billed { value, paid_ref })),
            Outcome::Call { error, paid_ref } => Err(PayError::Call { error, paid_ref }),
            Outcome::Skipped(u) => Ok(Once::Skipped(u)),
            Outcome::OutOfMoney(e) => Err(PayError::OutOfMoney(e)),
            Outcome::Stopped(s) => Err(PayError::Stopped(s)),
            Outcome::Panicked(p) => resume_unwind(p),
        }
    }
}

struct TaskCtx<T, E> {
    day_refusal: Arc<std::sync::Mutex<Option<Exhausted>>>,
    engine: Arc<dyn Engine>,
    route: Route,
    cancel: CancelCheck,
    hub: Arc<Hub>,
    id: ReservationId,
    hold: Hold,
    weighed: Weighed,
    authority: Option<Authority>,
    inflight: InFlight,
    tx: oneshot::Sender<Delivered<T, E>>,
}

/// Ends a started job's overshoot when the job's closure returns, panics or is dropped. It calls nothing on the ledger: the overshoot is only
/// a flag the Spends of the job read, as `CapGuard` is for a cap's cancel flag.
struct Lent(Arc<AtomicBool>);

impl Drop for Lent {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

enum Phase {
    /// Nothing is known to have been sent: a drop voids (the void finds the row, or tombstones).
    NotDispatched,
    /// The closure may have sent: a drop settles whatever `Actual` is stored.
    InFlight {
        ticket: Ticket,
        actual: Actual,
    },
    Done,
}

/// Owns the close of one call. Its `Drop` is the only thing that runs when the task is aborted
/// (runtime shutdown): it cannot await, so it hands the close to the outbox.
struct CloseGuard {
    engine: Arc<dyn Engine>,
    hub: Arc<Hub>,
    route: Route,
    id: ReservationId,
    hold: Hold,
    proof: NotSent,
    phase: Phase,
    /// Set by the caller the instant it took the outcome: an abort between "taken" and "settled"
    /// must still settle Received.
    taken: Option<Arc<AtomicBool>>,
    /// Released after `settle`/`void` finishes (or hands off to the outbox) so waiting siblings
    /// wake with the newly freed headroom.
    active_hold: Option<ActiveHold>,
    // Dropped after `Drop::drop` has counted the hand-off in the outbox.
    _inflight: InFlight,
}

impl CloseGuard {
    fn done(&mut self) {
        self.phase = Phase::Done;
        self.active_hold.take();
    }

    fn void_item(&self) -> PendingClose {
        PendingClose::Void {
            id: self.id,
            hold: self.hold,
            route: self.route,
            proof: self.proof,
        }
    }

    /// Voids this call's own reservation; a failed void goes to the outbox. Returns after one
    /// attempt: the caller's answer never waits for a down ledger twice.
    async fn void_now(&mut self) {
        let r = self
            .engine
            .void(self.id, self.hold, &self.route, self.proof)
            .await;
        if r.is_err() {
            self.hand_off(self.void_item()).await;
        }
        self.done();
    }

    async fn hand_off(&mut self, item: PendingClose) {
        let hold = self.active_hold.take();
        if let Err((item, hold)) = self.hub.submit_with_hold(self.engine.clone(), item, hold) {
            self.hub.close_inline(&*self.engine, item).await;
            drop(hold);
        }
    }
}

impl Drop for CloseGuard {
    fn drop(&mut self) {
        let item = match std::mem::replace(&mut self.phase, Phase::Done) {
            Phase::NotDispatched => self.void_item(),
            Phase::InFlight { ticket, mut actual } => {
                if let (Actual::Stated { delivery, .. }, Some(taken)) = (&mut actual, &self.taken) {
                    if taken.load(Ordering::SeqCst) {
                        *delivery = Delivery::Received;
                    }
                }
                PendingClose::Settle { ticket, actual }
            }
            Phase::Done => return,
        };
        let hold = self.active_hold.take();
        if let Err((item, _hold)) = self.hub.submit_with_hold(self.engine.clone(), item, hold) {
            self.hub.orphan(&item);
            tracing::error!(id = %self.id.uuid(), "outbox is gone: the row stays open for the sweep");
        }
    }
}

fn classify(kind: CostKind, returned: Returned) -> Actual {
    match kind {
        CostKind::Stated { cost, listed } => Actual::Stated {
            cost,
            listed,
            delivery: Delivery::Unreceived,
            returned,
        },
        CostKind::Unknown => Actual::Unknown {
            ended: Ended::Returned(returned),
        },
    }
}

fn panic_text(p: &Box<dyn Any + Send>) -> String {
    p.downcast_ref::<&str>()
        .map(|s| (*s).to_owned())
        .or_else(|| p.downcast_ref::<String>().cloned())
        .unwrap_or_else(|| "non-string panic".to_owned())
}

async fn task_body<T, E, F, Fut>(ctx: TaskCtx<T, E>, call: F)
where
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<T, E>> + Send + 'static,
    T: Metered + Send + 'static,
    E: MeteredErr + Send + 'static,
{
    let TaskCtx {
        day_refusal,
        engine,
        route,
        cancel,
        hub,
        id,
        hold,
        weighed,
        authority,
        inflight,
        tx,
    } = ctx;
    let attempt = Attempt::new();
    let mut guard = CloseGuard {
        engine: engine.clone(),
        hub,
        route,
        id,
        hold,
        proof: NotSent::by_attempt(&attempt),
        phase: Phase::NotDispatched,
        taken: None,
        active_hold: None,
        _inflight: inflight,
    };
    let reply = |outcome: Outcome<T, E>, tx: oneshot::Sender<Delivered<T, E>>| {
        let (ack, _rx) = Ack::pair();
        // The caller may have dropped its future: there is nobody to tell, and the row says it.
        sent_or_gone(tx.send(Delivered { outcome, ack }));
    };

    // Step 1: reserve. If refused solely because admitted (or concurrently admitting) sibling
    // calls on this same route are temporarily holding the headroom, wait for a sibling
    // settle/void and re-try admission.
    let t0 = guard.hub.clock().now();
    let mut retried_stale = false;
    let admitted = loop {
        let release_before = guard.hub.release_seq();
        let pending_reserve = guard.hub.begin_pending_reserve(route, hold.amount());
        let reserved = engine
            .reserve(id, hold, &route, &attempt, weighed, authority.as_ref())
            .await;
        match reserved {
            Ok(Reserve::Admitted(a)) => {
                guard.active_hold = Some(pending_reserve.promote_to_active(a.held));
                break a;
            }
            Ok(Reserve::Replayed(rep)) => {
                drop(pending_reserve);
                let reserve_ms = (guard.hub.clock().now() - t0).num_milliseconds();
                tracing::Span::current().record("reserve_ms", reserve_ms);
                guard.done();
                let outcome = match prior_of(id, &rep) {
                    Ok(prior) => Outcome::Skipped(Skipped {
                        paid_ref: rep.paid_ref,
                        prior,
                    }),
                    Err(ReserveError::Misuse(m)) => Outcome::Stopped(Stopped::Misuse(m)),
                    Err(ReserveError::Ledger(fault)) => Outcome::Stopped(Stopped::LedgerDown {
                        fault,
                        id: id.uuid(),
                    }),
                };
                return reply(outcome, tx);
            }
            Ok(Reserve::Exhausted(e)) => {
                // Drop our own rejected pending reserve BEFORE checking siblings so we never
                // count our own refused request as reducible headroom.
                drop(pending_reserve);
                match guard
                    .hub
                    .wait_for_room(route, release_before, e, weighed, &cancel, &mut retried_stale)
                    .await
                {
                    WaitOutcome::Retry => continue,
                    WaitOutcome::Cancelled => {
                        let reserve_ms = (guard.hub.clock().now() - t0).num_milliseconds();
                        tracing::Span::current().record("reserve_ms", reserve_ms);
                        guard.done();
                        return reply(Outcome::Stopped(Stopped::Cancelled), tx);
                    }
                    WaitOutcome::CancelPanicked(p) => {
                        tracing::error!(panic = %panic_text(&p), "a CancelCheck panicked while waiting for room");
                        guard.done();
                        return reply(Outcome::Panicked(p), tx);
                    }
                    WaitOutcome::Exhausted => {
                        let reserve_ms = (guard.hub.clock().now() - t0).num_milliseconds();
                        tracing::Span::current().record("reserve_ms", reserve_ms);
                        // Before the save: this call is known refused, so a task dropped during it has nothing to void.
                        guard.done();
                        let outcome = match keep_refusal(&*engine, route, authority.as_ref(), &day_refusal, e).await {
                            Ok(()) => Outcome::OutOfMoney(e),
                            Err(fault) => Outcome::Stopped(Stopped::LedgerDown {
                                fault,
                                id: id.uuid(),
                            }),
                        };
                        return reply(outcome, tx);
                    }
                }
            }
            Ok(Reserve::Sealed(reason)) => {
                drop(pending_reserve);
                let reserve_ms = (guard.hub.clock().now() - t0).num_milliseconds();
                tracing::Span::current().record("reserve_ms", reserve_ms);
                guard.done();
                return reply(Outcome::Stopped(Stopped::Sealed { reason }), tx);
            }
            Ok(Reserve::NoAuthority(failed)) => {
                drop(pending_reserve);
                let reserve_ms = (guard.hub.clock().now() - t0).num_milliseconds();
                tracing::Span::current().record("reserve_ms", reserve_ms);
                guard.done();
                return reply(Outcome::Stopped(Stopped::Authority(failed)), tx);
            }
            Err(ReserveError::Misuse(m)) => {
                drop(pending_reserve);
                let reserve_ms = (guard.hub.clock().now() - t0).num_milliseconds();
                tracing::Span::current().record("reserve_ms", reserve_ms);
                guard.done();
                return reply(Outcome::Stopped(Stopped::Misuse(m)), tx);
            }
            Err(ReserveError::Ledger(fault)) => {
                // Promote to active BEFORE voiding so if our lost reply committed a row and
                // void hands off to the outbox, siblings still see it as reducible until voided.
                guard.active_hold = Some(pending_reserve.promote_to_active(hold.amount()));
                let reserve_ms = (guard.hub.clock().now() - t0).num_milliseconds();
                tracing::Span::current().record("reserve_ms", reserve_ms);
                // Its own lost reply may have committed a row: void exactly what this attempt wrote.
                guard.void_now().await;
                return reply(
                    Outcome::Stopped(Stopped::LedgerDown {
                        fault,
                        id: id.uuid(),
                    }),
                    tx,
                );
            }
        }
    };
    let reserve_ms = (guard.hub.clock().now() - t0).num_milliseconds();
    tracing::Span::current().record("reserve_ms", reserve_ms);
    let ticket = admitted.ticket;
    let paid_ref = ticket.paid_ref;

    // Step 2: the cancel poll, once, after admission.
    match catch_unwind(AssertUnwindSafe(|| cancel.cancelled())) {
        Ok(true) => {
            guard.void_now().await;
            return reply(Outcome::Stopped(Stopped::Cancelled), tx);
        }
        Ok(false) => {}
        Err(p) => {
            tracing::error!(panic = %panic_text(&p), "a CancelCheck panicked; the hold is voided");
            guard.void_now().await;
            return reply(Outcome::Panicked(p), tx);
        }
    }

    // Step 3: the guard is InFlight BEFORE the closure runs (its synchronous prefix may send).
    guard.phase = Phase::InFlight {
        ticket: ticket.clone(),
        actual: Actual::Unknown { ended: Ended::Lost },
    };
    let fut = match catch_unwind(AssertUnwindSafe(call)) {
        Ok(f) => f,
        Err(p) => return panicked(guard, tx, p).await,
    };
    // One poll: the call completes AND its cost is read AND the guard's slot is written, with no
    // await point between (C62). A panic in `cost()` leaves the slot at Unknown{Lost}.
    let result = AssertUnwindSafe(async {
        let result = fut.await;
        let actual = match &result {
            Ok(v) => classify(Metered::cost(v).kind(), Returned::Ok),
            Err(e) => classify(MeteredErr::cost(e).kind(), Returned::Err),
        };
        if let Phase::InFlight { actual: slot, .. } = &mut guard.phase {
            *slot = actual;
        }
        result
    })
    .catch_unwind()
    .await;
    let result = match result {
        Ok(r) => r,
        Err(p) => return panicked(guard, tx, p).await,
    };

    // Step 4: deliver the result BEFORE settling, with an ack.
    let stored = match &guard.phase {
        Phase::InFlight { actual, .. } => *actual,
        _ => Actual::Unknown { ended: Ended::Lost },
    };
    #[cfg(feature = "fakes")]
    guard.hub.park_after_complete().await;
    let settle_started = guard.hub.clock().now();
    let outcome = match result {
        Ok(value) => Outcome::Sent { value, paid_ref },
        Err(error) => Outcome::Call { error, paid_ref },
    };
    let (ack, (taken, ack_rx)) = Ack::pair();
    let final_actual = match stored {
        // An Unknown result settles Unknown whether or not the caller is there.
        Actual::Unknown { .. } => {
            // An Unknown result settles Unknown whether or not the caller is there.
            sent_or_gone(tx.send(Delivered { outcome, ack }));
            stored
        }
        Actual::Stated {
            cost,
            listed,
            returned,
            ..
        } => {
            guard.taken = Some(taken.clone());
            let delivery = match tx.send(Delivered { outcome, ack }) {
                Ok(()) => match ack_rx.await {
                    Ok(()) => Delivery::Received,
                    Err(_) => Delivery::Unreceived,
                },
                Err(_) => Delivery::Unreceived,
            };
            Actual::Stated {
                cost,
                listed,
                delivery,
                returned,
            }
        }
    };

    // Step 5: settle; any returned failure goes to the outbox.
    if let Phase::InFlight { actual, .. } = &mut guard.phase {
        *actual = final_actual;
    }
    match engine.settle(&ticket, final_actual).await {
        Ok(_) => {}
        Err(e @ (SettleError::Conflict { .. } | SettleError::UnknownReservation(_))) => {
            tracing::error!(?e, "settle answered with a bug; dropped, never retried");
        }
        Err(SettleError::Ledger(_)) => {
            guard
                .hand_off(PendingClose::Settle {
                    ticket: ticket.clone(),
                    actual: final_actual,
                })
                .await;
        }
    }
    guard.done();
    let settle_lag_ms = (guard.hub.clock().now() - settle_started).num_milliseconds();
    tracing::Span::current().record("settle_lag_ms", settle_lag_ms);
}

/// A panic in the closure, its future, `cost()`: the row settles Unknown (the slot is still
/// `Unknown{Lost}` unless the call completed), then the panic resumes in the caller if it is
/// still there, else is logged.
async fn panicked<T, E>(
    mut guard: CloseGuard,
    tx: oneshot::Sender<Delivered<T, E>>,
    p: Box<dyn Any + Send>,
) {
    let (ticket, actual) = match std::mem::replace(&mut guard.phase, Phase::Done) {
        Phase::InFlight { ticket, actual } => (ticket, actual),
        _ => return,
    };
    // A panic in `cost()` after the call completed leaves the slot Unknown{Lost}; a panic before
    // completion never wrote it.
    let actual = match actual {
        Actual::Unknown { .. } => Actual::Unknown { ended: Ended::Lost },
        stated => stated,
    };
    if let Err(SettleError::Ledger(_)) = guard.engine.settle(&ticket, actual).await {
        guard
            .hand_off(PendingClose::Settle { ticket, actual })
            .await;
    }
    let (ack, _rx) = Ack::pair();
    if tx
        .send(Delivered {
            outcome: Outcome::Panicked(p),
            ack,
        })
        .is_err()
    {
        tracing::error!("a paid call panicked and its caller was gone; the row is settled Unknown");
    }
}

/// The keyed replay mapping (DETAIL, Engine step 1): a pure function of the row as it is now.
/// `Billed` needs Ok and a delivered reply and a cost; `Voided` needs "no call ran" or "the call
/// returned Err and the provider said free"; everything else a call touched is `Undecided`.
pub(crate) fn prior_of(key: ReservationId, rep: &Replay) -> Result<Prior, ReserveError> {
    let voided = || Prior::Voided {
        retry_under: key.successor(),
    };
    let failed_billed = |m: Usd| Prior::Undecided(Undecided::Failed(ErrCost::Billed(m)));
    let returned = match rep.ended {
        Some(Ended::Returned(r)) => Some(r),
        _ => None,
    };
    Ok(match (rep.charge, returned) {
        (Charge::Held(_), _) => Prior::Undecided(Undecided::InFlight),
        (Charge::Voided, _) => voided(),
        (Charge::Replayed(_), _) => {
            return Err(ReserveError::Misuse(Misuse::KeyIsReplay {
                key: key.uuid(),
            }));
        }
        (Charge::Stated(m), Some(Returned::Ok)) => Prior::Billed(m),
        (Charge::Stated(m), Some(Returned::Err)) | (Charge::Unclaimed(m), Some(Returned::Err)) => {
            if m == Usd::ZERO {
                voided()
            } else {
                failed_billed(m)
            }
        }
        (Charge::Unclaimed(m), Some(Returned::Ok)) => Prior::Undecided(Undecided::Unclaimed(m)),
        (Charge::Unknown { bound }, Some(Returned::Err)) => {
            Prior::Undecided(Undecided::Failed(ErrCost::Unknown { bound }))
        }
        (Charge::Unknown { bound }, _) => Prior::Undecided(Undecided::Unknown { bound }),
        // A stated or unclaimed row with no recorded result cannot be written by the settle table (a
        // stated settle is never Lost); the v1 migration writes them (`ended = lost`), and it never
        // reads Billed. Its bound is the row's own hold: a stated amount is a cost, not a hold.
        (Charge::Stated(_) | Charge::Unclaimed(_), None) => match rep.hold {
            Some(bound) => Prior::Undecided(Undecided::Unknown { bound }),
            None => {
                return Err(ReserveError::Ledger(corrupt(Table::Reservation)));
            }
        },
    })
}

/// Every refusal a caller hears passes through here. Under named work a daily-limit refusal is saved first, because the caller
/// may keep only a coarse answer and die, and memory comes after the save because a reader of memory would otherwise call a failed
/// save a daily pause. `authority` only says this Spend is named work and is never checked: saving a true refusal buys nothing, as a
/// receipt does not.
async fn keep_refusal(
    engine: &dyn Engine,
    route: Route,
    authority: Option<&Authority>,
    observed: &std::sync::Mutex<Option<Exhausted>>,
    refusal: Exhausted,
) -> Result<(), LedgerFault> {
    if refusal.limit != Limit::PayerDay {
        return Ok(());
    }
    match (authority, route) {
        (None, _) => {}
        (Some(_), Route::Cap(meter)) => engine.keep_daily_limit_refusal(meter, refusal).await?,
        // Authority comes only from `Work`, which always routes through a cap: this is a bug in this crate, and a refusal
        // that could not be saved must not reach a caller.
        (Some(_), Route::Ambient(_)) => return Err(corrupt(Table::Meter)),
    }
    crate::util::lock(observed).get_or_insert(refusal);
    Ok(())
}
