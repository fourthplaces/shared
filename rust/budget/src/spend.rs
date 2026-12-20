//! `Spend`: the two verbs, the switch and the start check. The mechanism (reserve, cancel poll, dispatch inside a
//! drop-safe guard, deliver with an ack, settle; DETAIL, Engine, steps 1-5) is `run`, which exists
//! only where an engine does. The third method, `with_cap`, is in `cap`.
//!
//! A build with neither feature `pg` nor `fakes` is the ORGAN build: it carries the types and the
//! five signatures a paid-call organ compiles against and no sqlx. No engine exists there, so no
//! `Spend` can be made: `SpendInner` is empty, and the bodies are `absurd`.

use std::fmt;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use crate::cost::{Billed, Effect, Metered, MeteredErr, Once, Repeatable};
use crate::errors::{Exhausted, LedgerFault, PayError, Sqlstate, StartFailed, Stopped, Table};
use crate::ids::ReservationId;
use crate::usd::Hold;
#[cfg(any(feature = "pg", feature = "fakes"))]
use crate::{
    authority::Authority,
    config::CancelCheck,
    engine::{Engine, Weighed, Route},
    hub::{CapCount, Hub},
    usd::Usd,
};

#[cfg(any(feature = "pg", feature = "fakes"))]
mod run;

/// Opaque, Clone, Send, Sync, no constructor. Paid calls, scoped limits, cancellation, and refusal evidence.
#[derive(Clone)]
pub struct Spend {
    inner: Arc<SpendInner>,
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) day_refusal: Arc<std::sync::Mutex<Option<Exhausted>>>,
}

/// The switch of one `Spend::cancellable`. It has no constructor: a switch that belonged to no
/// Spend would be a way to say "stop" that stops nothing.
#[derive(Clone)]
pub struct Cancel {
    off: Arc<AtomicBool>,
    #[cfg(any(feature = "pg", feature = "fakes"))]
    notify: Arc<tokio::sync::Notify>,
    #[cfg(any(feature = "pg", feature = "fakes"))]
    hub: Arc<Hub>,
}

impl fmt::Debug for Cancel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Cancel").field("off", &self.off).finish()
    }
}

impl Cancel {
    /// From now on every call begun through the paired Spend, or a clone of it, or a cap opened
    /// under it, is refused `Stopped::Cancelled` for $0. Also wakes any in-flight observer of
    /// [`Spend::cancelled`] immediately. Idempotent, and never waits.
    pub fn now(&self) {
        self.off.store(true, Ordering::SeqCst);
        #[cfg(any(feature = "pg", feature = "fakes"))]
        {
            self.notify.notify_waiters();
            self.hub.wake_all_route_waiters();
        }
    }
}

#[cfg(any(feature = "pg", feature = "fakes"))]
struct SpendInner {
    engine: Arc<dyn Engine>,
    route: Route,
    cancel: CancelCheck,
    hub: Arc<Hub>,
    /// The cap this Spend belongs to and every cap above it (empty for an ambient Spend): each
    /// counts the calls begun through it, so a cap's end can wait for them.
    caps: Vec<Arc<CapCount>>,
    /// Where this Spend's calls are weighed. Every copy of a Spend carries it (`derive`, `with_cap`, `cancellable`), so a
    /// started job's overshoot follows the work it hands out.
    admit: Admit,
    /// The worker this Spend belongs to, when it came from named work: every reservation and every cap opened
    /// through it checks that worker first. Every copy carries it, so a derived Spend cannot buy unchecked.
    authority: Option<Authority>,
}

/// How a Spend's calls are weighed against the limits they meet. `Plain` is every Spend but the one `with_room` hands its closure.
#[cfg(any(feature = "pg", feature = "fakes"))]
#[derive(Clone)]
pub(crate) enum Admit {
    Plain,
    /// `most` is the app's one overshoot, for the allowance only. `live` goes false when the job's closure returns, panics or is dropped, so a Spend that
    /// leaked out of the job is weighed at the limit again: the room was lent for the job, not for whoever holds a clone.
    Started { most: Usd, live: Arc<AtomicBool> },
}

#[cfg(any(feature = "pg", feature = "fakes"))]
impl Admit {
    /// Read at the moment a call begins, so a call already begun keeps the weighing it began under.
    pub(crate) fn weighed(&self) -> Weighed {
        match self {
            Admit::Started { most, live } if live.load(Ordering::SeqCst) => {
                Weighed::PastTheLimitBy(*most)
            }
            Admit::Started { .. } | Admit::Plain => Weighed::AtTheLimit,
        }
    }
}

/// Empty: there is no engine to spend through, so there is no `Spend` to hold one.
#[cfg(not(any(feature = "pg", feature = "fakes")))]
enum SpendInner {}

impl fmt::Debug for Spend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Spend(..)")
    }
}

#[cfg(not(any(feature = "pg", feature = "fakes")))]
impl Spend {
    /// Why the organ build's bodies need no engine: a `Spend` cannot exist here.
    pub(crate) fn absurd(&self) -> ! {
        match *self.inner {}
    }

    fn switched(&self) -> (Spend, Cancel) {
        self.absurd()
    }

    async fn started<R, Fut>(
        &self,
        _hold: Hold,
        _f: impl FnOnce(Spend) -> Fut,
    ) -> Result<R, StartFailed>
    where
        Fut: Future<Output = R> + Send,
    {
        self.absurd()
    }

    async fn run<T, E, F, Fut>(
        &self,
        _key: Option<ReservationId>,
        _hold: Hold,
        _call: F,
    ) -> Result<Once<T>, PayError<E>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: Metered + Send + 'static,
        E: MeteredErr + Send + 'static,
    {
        self.absurd()
    }
}

impl Spend {
    /// The first payer-day refusal this attempt observed, including its nested caps, clones,
    /// cancellable copies and start checks. Other exhausted limits are not recorded here.
    /// Evidence survives an organ that returns a coarser money outcome; it is not a fresh admission
    /// read and never authorizes a call. A new root work attempt starts with no evidence. This is
    /// one process's memory: `Work::daily_limit_refusal` is the saved answer another worker can read.
    pub fn daily_limit_refusal(&self) -> Option<Exhausted> {
        #[cfg(any(feature = "pg", feature = "fakes"))]
        { *crate::util::lock(&self.day_refusal) }
        #[cfg(not(any(feature = "pg", feature = "fakes")))]
        { self.absurd() }
    }

    /// Whether this `Spend` (or any enclosing scope it was derived from) has been cancelled.
    pub fn is_cancelled(&self) -> bool {
        #[cfg(any(feature = "pg", feature = "fakes"))]
        {
            self.inner.cancel.cancelled()
        }
        #[cfg(not(any(feature = "pg", feature = "fakes")))]
        {
            self.absurd()
        }
    }

    /// Resolves once this `Spend` (or any enclosing scope it was derived from) is cancelled.
    /// Never resolves for an uncancellable `Spend`. Lets a transport (such as `ai-client`) abort
    /// an in-flight HTTP request promptly on `Cancel::now()` instead of hanging until timeout,
    /// while settling `Actual::Unknown` whenever bytes may already have been flushed.
    pub async fn cancelled(&self) {
        #[cfg(any(feature = "pg", feature = "fakes"))]
        {
            self.inner.cancel.wait_cancelled().await;
        }
        #[cfg(not(any(feature = "pg", feature = "fakes")))]
        {
            self.absurd()
        }
    }

    /// Whether the soft allocation behind this `Spend` has reached its target in committed spend
    /// (settled charges plus permanent closed `Unknown` bounds per Rule U, excluding transient open
    /// holds so concurrent reservation spikes never trip an irreversible wind-down). `Ok(false)`
    /// for a hard allowance or an ambient Spend. A ledger fault propagates; it must not be read as
    /// "nothing spent".
    pub async fn should_wind_down(&self) -> Result<bool, LedgerFault> {
        #[cfg(any(feature = "pg", feature = "fakes"))]
        {
            match self.inner.route {
                Route::Ambient(_) => Ok(false),
                Route::Cap(meter) => self.inner.engine.should_wind_down(meter).await,
            }
        }
        #[cfg(not(any(feature = "pg", feature = "fakes")))]
        { self.absurd() }
    }
}

impl Spend {
    /// Holds `price`, runs `call` once, records its cost. A fresh reservation id per call.
    /// `call` is a `FnOnce` CLOSURE returning the future: budget invokes it only AFTER the hold is
    /// admitted and the cancel check passed, inside the spawned task, and DROPS IT UNCALLED on
    /// every refusal. Dropping the returned future abandons the await, never the reserve, call or
    /// settle. A `pay` future dropped before its first poll did nothing.
    /// Settling is ASYNCHRONOUS: when `pay` returns, the row may still be open, so a read of its
    /// cost right after can show the hold, not the charge (`PgLedger::flush` waits for all of them;
    /// the fake's `charge_of` waits for one). A retried `pay` is a NEW reservation and a new cost.
    /// A capped `Spend` is cancelled by dropping or panicking its `with_work` or `with_cap` closure; only an
    /// ambient Spend takes a `CancelCheck`.
    pub async fn pay<T, E, F, Fut>(
        &self,
        price: impl Into<Hold>,
        call: F,
    ) -> Result<Billed<T>, PayError<E>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: Metered<Kind = Repeatable> + Send + 'static,
        E: MeteredErr + Send + 'static,
    {
        match self.run(None, price.into(), call).await? {
            Once::Sent(b) => Ok(b),
            // `pay` mints the id itself, so a row already under it is the ledger's primary key met
            // twice: what Postgres reports as unique_violation. It is not a claim about the
            // caller's key (there is none), so it must not read as `Misuse::KeyIsReplay`.
            Once::Skipped(u) => Err(PayError::Stopped(Stopped::LedgerDown {
                fault: LedgerFault::Bug {
                    sqlstate: Sqlstate::Code(*b"23505"),
                    table: Some(Table::Reservation.name()),
                },
                id: u.paid_ref.uuid(),
            })),
        }
    }

    /// At most ONE paid call under `key`. A row already under it for the SAME payer and allowance
    /// (whatever its hold) means `call` is never invoked: `Ok(Once::Skipped(..))`. A row under it
    /// that belongs to another payer or allowance is `Misuse::KeyOwnedElsewhere`. The cancel
    /// check is not polled on a replay.
    pub async fn pay_once<T, E, F, Fut>(
        &self,
        key: ReservationId,
        price: impl Into<Hold>,
        call: F,
    ) -> Result<Once<T>, PayError<E>>
    where
        F: FnOnce() -> Fut + Send + 'static,
        Fut: Future<Output = Result<T, E>> + Send + 'static,
        T: Metered<Kind = Effect> + Send + 'static,
        E: MeteredErr + Send + 'static,
    {
        self.run(Some(key), price.into(), call).await
    }
}

impl Spend {
    /// The same money, switchable. Same route, same caps and same cancel check as `self`, so every
    /// call through the returned Spend counts at every level `self` counts at, and the cap's end
    /// still waits for it. `self` and its other handles are untouched: a second `cancellable` of
    /// the same Spend has its own switch. A Spend nested under the returned one (`with_cap`) stops
    /// with it.
    ///
    /// Why it exists: the code that decides "this work is over" is often not the code that buys
    /// inside it, and the only thing both hold is a `Spend`. Dropping the cap's closure is the end
    /// of the cap, not a stop inside it.
    pub fn cancellable(&self) -> (Spend, Cancel) {
        self.switched()
    }

    /// The start check: asks, before any work, whether a call of `hold` would be admitted right now at every limit this Spend has
    /// (the nested cap, the allowance, the payer's day), and runs `f` only if it would. No room: `f` is dropped uncalled, no hold is
    /// made, and the answer says which limit and why (`StartFailed`). Under named work a daily-limit refusal is saved before it is
    /// returned, whichever worker heard it; a save that fails is `StartFailed::Ledger`, never `OutOfMoney`.
    ///
    /// The check itself writes nothing, so it asks the same question `pay(hold)` would be asked and says what `pay` would say, but
    /// it reserves nothing: a second job started on the same room is told "room" too. It is a door, not a lock.
    ///
    /// `f` gets a Spend that, for as long as `f` runs, may pass the allowance's limit by the app's one
    /// overshoot (`LedgerPolicy::room_overshoot_micro_usd`). The payer's day and nested caps remain hard.
    /// All concurrent jobs share that allowance overshoot; it is not granted per job. An earlier overrun
    /// does not itself stop a started job, but its full cost remains counted against every limit.
    /// Copies and nested caps keep the allowance overshoot while `f` runs. A copy that outlives `f` is
    /// plain again. Another `with_room` always checks the strict limits. Seals, cancellation and ledger
    /// faults still stop work. Actual provider costs above their holds are recorded, never truncated.
    ///
    /// Why it exists: a job that is refused at its first call has already written its row, its group, its note. Asking first turns "no
    /// money" into "nothing started", the one answer that needs no cleanup.
    pub async fn with_room<R, Fut>(
        &self,
        hold: impl Into<Hold>,
        f: impl FnOnce(Spend) -> Fut,
    ) -> Result<R, StartFailed>
    where
        Fut: Future<Output = R> + Send,
    {
        self.started(hold.into(), f).await
    }
}
