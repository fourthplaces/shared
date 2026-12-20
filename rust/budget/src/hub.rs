//! The in-process half of "a known cost is never dropped": the in-flight counters, the per-cap
//! counter a cap's end waits on, and the outbox that re-submits every failed settle, void or seal.
//!
//! The outbox runs on an OS thread and a current-thread runtime THE HUB owns, so it outlives
//! whatever runtime built the ledger or runs a call (DETAIL, Engine; C41, C51).

use std::any::Any;
use std::collections::HashMap;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::future::{select, Either};
use tokio::sync::{mpsc, Notify};

use crate::config::{Backoff, CancelCheck, Clock, Pending};
use crate::engine::{Charged, Engine, PendingClose, Route, SettleError, Settlement, Voided, Weighed};
use crate::errors::{Exhausted, Limit};
use crate::ids::MeterId;
use crate::usd::Usd;

/// Counters every `flush` reads. `in_flight` is read BEFORE the outbox counters because a task
/// raises an outbox counter before it releases its in-flight token.
#[derive(Default)]
pub(crate) struct Shared {
    in_flight: AtomicU64,
    settles: AtomicU32,
    voids: AtomicU32,
    seals: AtomicU32,
    /// Closes nobody can ever run (see `Hub::orphan`), kept apart so a test can acknowledge them.
    orphan_settles: AtomicU32,
    orphan_voids: AtomicU32,
    orphan_seals: AtomicU32,
    notify: Notify,
}

impl Shared {
    fn snapshot(&self) -> Pending {
        let in_flight = self.in_flight.load(Ordering::SeqCst);
        Pending {
            in_flight: u32::try_from(in_flight).unwrap_or(u32::MAX),
            settles: self.settles.load(Ordering::SeqCst) + self.orphan_settles.load(Ordering::SeqCst),
            voids: self.voids.load(Ordering::SeqCst) + self.orphan_voids.load(Ordering::SeqCst),
            seals: self.seals.load(Ordering::SeqCst) + self.orphan_seals.load(Ordering::SeqCst),
        }
    }

    fn orphan_counter(&self, item: &PendingClose) -> &AtomicU32 {
        match item {
            PendingClose::Settle { .. } => &self.orphan_settles,
            PendingClose::Void { .. } => &self.orphan_voids,
            PendingClose::Seal { .. } => &self.orphan_seals,
        }
    }

    fn counter(&self, item: &PendingClose) -> &AtomicU32 {
        match item {
            PendingClose::Settle { .. } => &self.settles,
            PendingClose::Void { .. } => &self.voids,
            PendingClose::Seal { .. } => &self.seals,
        }
    }
}

/// The calls one cap (its Spends, nested ones included) has begun and not yet answered or handed
/// over: what the cap's end waits on before it seals, plus the cap's `MeterId` so child caps know
/// their full ancestor meter chain for overrun-settle synchronization.
pub(crate) struct CapCount {
    meter: MeterId,
    n: AtomicU64,
    notify: Notify,
}

impl CapCount {
    pub(crate) fn for_meter(meter: MeterId) -> Self {
        Self {
            meter,
            n: AtomicU64::new(0),
            notify: Notify::new(),
        }
    }

    pub(crate) fn meter(&self) -> MeterId {
        self.meter
    }
    /// Waits until zero, or `within` elapses (not an error). Returns the count left.
    pub(crate) async fn quiesce(&self, within: Duration) -> u64 {
        let zero = async {
            loop {
                let mut notified = Box::pin(self.notify.notified());
                notified.as_mut().enable();
                if self.n.load(Ordering::SeqCst) == 0 {
                    return;
                }
                notified.await;
            }
        };
        // Expiry is not an error: the seal reports what is still open as `Open`.
        match tokio::time::timeout(within, zero).await {
            Ok(()) | Err(_) => self.n.load(Ordering::SeqCst),
        }
    }
}

/// RAII token for one paid call reserved-or-about-to-be whose close is not yet answered or handed
/// to the outbox. Registered by `pay`'s own body BEFORE it spawns; released only after the close
/// was answered OR its `PendingClose` is counted in the outbox, so `flush` never sees a gap.
pub(crate) struct InFlight {
    shared: Arc<Shared>,
    caps: Vec<Arc<CapCount>>,
}

impl InFlight {
    /// `caps`: the Spend's own cap and every cap above it (empty for an ambient Spend).
    pub(crate) fn begin(hub: &Hub, caps: &[Arc<CapCount>]) -> InFlight {
        hub.shared.in_flight.fetch_add(1, Ordering::SeqCst);
        for c in caps {
            c.n.fetch_add(1, Ordering::SeqCst);
        }
        InFlight {
            shared: hub.shared.clone(),
            caps: caps.to_vec(),
        }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        self.shared.in_flight.fetch_sub(1, Ordering::SeqCst);
        self.shared.notify.notify_waiters();
        for c in &self.caps {
            c.n.fetch_sub(1, Ordering::SeqCst);
            c.notify.notify_waiters();
        }
    }
}

enum Envelope {
    Close {
        engine: Arc<dyn Engine>,
        item: PendingClose,
        hold: Option<RouteHold>,
    },
    /// Test hook: the outbox thread exits at once (C51g).
    #[cfg(feature = "fakes")]
    Kill,
}

/// Whether a completed (or abandoned) close may have freed headroom in the ledger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseOutcome {
    /// A stated settle below its hold/unknown bound, a lost-reply retry of a stated settle, or a
    /// released/already-closed void committed: ledger headroom may have increased, so waiting
    /// siblings should observe a release bump and retry admission.
    MayHaveFreed,
    /// No headroom was freed: a stated settle at or above its hold/unknown bound (`cost >= held`),
    /// an `Unknown` close (Rule U keeps the hold counted), a `Tombstoned` or `NotYours` void (no
    /// row existed for this attempt), or a terminal bug / dead-outbox orphan that left the row for
    /// the sweep. Waiters re-evaluate without bumping `release_seq`.
    NoHeadroomFreed,
}

impl CloseOutcome {
    pub(crate) fn of_settle(settlement: Settlement) -> Self {
        match settlement {
            Settlement::Closed {
                held,
                charged: Charged::Amount(cost),
            } => {
                if cost < held {
                    CloseOutcome::MayHaveFreed
                } else {
                    CloseOutcome::NoHeadroomFreed
                }
            }
            Settlement::Corrected {
                was_unknown_at,
                charged,
            } => {
                if charged < was_unknown_at {
                    CloseOutcome::MayHaveFreed
                } else {
                    CloseOutcome::NoHeadroomFreed
                }
            }
            Settlement::AlreadyClosed {
                charged: Charged::Amount(_),
            } => CloseOutcome::MayHaveFreed,
            Settlement::Closed {
                charged: Charged::Unknown,
                ..
            }
            | Settlement::AlreadyClosed {
                charged: Charged::Unknown,
            } => CloseOutcome::NoHeadroomFreed,
        }
    }

    pub(crate) fn of_void(voided: Voided) -> Self {
        match voided {
            Voided::Released { .. } | Voided::AlreadyClosed => CloseOutcome::MayHaveFreed,
            Voided::Tombstoned | Voided::NotYours => CloseOutcome::NoHeadroomFreed,
        }
    }
}

struct RouteHoldState {
    /// Sum of admitted (or fault-voiding) in-flight holds on this route (`u128` so many large
    /// holds can never saturate `u64`).
    active_micro_usd: u128,
    /// Count of live `Active` tokens on this route (keeps the entry pinned while any hold exists).
    active_count: usize,
    /// Count of live `Active` holds on this `Route::Cap(_)` whose call already completed with
    /// `stated cost > hold` and whose initial inline `engine.settle` is still in flight. Subsequent
    /// `Weighed::AtTheLimit` calls wait for this to hit zero so they observe `Limit::Overrun` from
    /// the ledger instead of racing ahead of async Step 5 settlement and spending more money.
    overrun_settling: usize,
    /// In-flight `engine.reserve` attempts on this route: `(pending_id, hold_micro_usd)`.
    /// Only attempts with `pending_id <= cutoff_id` could causally have committed in the ledger
    /// before a refusal observed at `cutoff_id`.
    pending: Vec<(u64, u64)>,
    /// Hub-wide monotonic release sequence of the last headroom-freeing close on this route,
    /// seeded from `RouteHolds::release_seq` (never reset to `0` on prune/recreate).
    last_release_seq: u64,
    /// Number of tasks currently waiting in `wait_for_room` on this route.
    waiters: usize,
    /// Notified when an `Active` hold completes (release or retire) or on cancel broadcast.
    active_notify: Arc<Notify>,
    /// Notified ONLY when a `Pending` reserve resolves (refused/dropped or promoted to `Active`).
    /// Waiters woken here re-evaluate in-memory and never issue a ledger RPC unless
    /// `last_release_seq` actually advanced.
    pending_notify: Arc<Notify>,
}

impl RouteHoldState {
    fn new(current_release_seq: u64) -> Self {
        Self {
            active_micro_usd: 0,
            active_count: 0,
            overrun_settling: 0,
            pending: Vec::new(),
            last_release_seq: current_release_seq,
            waiters: 0,
            active_notify: Arc::new(Notify::new()),
            pending_notify: Arc::new(Notify::new()),
        }
    }

    fn is_idle(&self) -> bool {
        self.active_count == 0
            && self.overrun_settling == 0
            && self.pending.is_empty()
            && self.waiters == 0
    }

    fn causal_pending(&self, cutoff_id: u64) -> (usize, u128) {
        let mut count = 0usize;
        let mut sum = 0u128;
        for &(id, amt) in &self.pending {
            if id <= cutoff_id {
                count += 1;
                sum += u128::from(amt);
            }
        }
        (count, sum)
    }

    fn remove_pending(&mut self, pending_id: u64) {
        if let Some(pos) = self.pending.iter().position(|&(id, _)| id == pending_id) {
            self.pending.swap_remove(pos);
        } else {
            tracing::error!(pending_id, "budget pending reserve missing during removal");
        }
    }

    fn sub_overrun_settling(&mut self, route: Route) {
        match self.overrun_settling.checked_sub(1) {
            Some(n) => self.overrun_settling = n,
            None => {
                tracing::error!(?route, "budget overrun_settling count underflow");
                self.overrun_settling = 0;
            }
        }
    }

    fn sub_active(&mut self, route: Route, held_micro_usd: u64) {
        match self.active_count.checked_sub(1) {
            Some(n) => self.active_count = n,
            None => {
                tracing::error!(?route, "budget active hold count underflow");
                self.active_count = 0;
            }
        }
        match self.active_micro_usd.checked_sub(u128::from(held_micro_usd)) {
            Some(v) => self.active_micro_usd = v,
            None => {
                tracing::error!(
                    ?route,
                    active_micro_usd = self.active_micro_usd,
                    held_micro_usd,
                    "budget active hold amount underflow"
                );
                self.active_micro_usd = 0;
            }
        }
    }
}

/// Shared per-route hold tracker held by both [`Hub`] and [`RouteHold`] without referencing
/// `Hub::tx` (preventing any `Arc` cycle with the outbox channel).
#[derive(Default)]
struct RouteHolds {
    map: Mutex<HashMap<Route, RouteHoldState>>,
    /// Hub-wide monotonic counter incremented ONLY when an `Active` hold completes with
    /// [`CloseOutcome::MayHaveFreed`]. Seeds newly created [`RouteHoldState::last_release_seq`]
    /// values so pruning and recreating an idle entry cannot suffer an ABA reset to `0`.
    release_seq: AtomicU64,
    /// Hub-wide monotonic counter assigning causal IDs to in-flight `engine.reserve` attempts.
    next_pending_id: AtomicU64,
}

impl RouteHolds {
    #[cfg(any(all(test, feature = "fakes"), feature = "contract-suite"))]
    fn release_seq(&self) -> u64 {
        self.release_seq.load(Ordering::SeqCst)
    }

    fn begin_pending_reserve(self: &Arc<Self>, route: Route, hold_micro_usd: u64) -> (RouteHold, u64) {
        let (pending_id, release_before) = {
            let mut map = crate::util::lock(&self.map);
            let pending_id = self.next_pending_id.fetch_add(1, Ordering::SeqCst) + 1;
            let current_seq = self.release_seq.load(Ordering::SeqCst);
            let entry = map
                .entry(route)
                .or_insert_with(|| RouteHoldState::new(current_seq));
            entry.pending.push((pending_id, hold_micro_usd));
            (pending_id, entry.last_release_seq)
        };
        let hold = RouteHold {
            holds: Arc::clone(self),
            route,
            phase: HoldPhase::Pending { id: pending_id },
        };
        (hold, release_before)
    }
}

enum HoldPhase {
    /// `engine.reserve` is in flight: counted only as a causal pending reserve (`id <= cutoff_id`).
    Pending { id: u64 },
    /// Admitted (or compensating-void after `ReserveError::Ledger` / task abort mid-reserve):
    /// kept alive until its settle or void completes (including across async outbox retries).
    Active {
        micro_usd: u64,
        overrun_settling: bool,
    },
    /// Already accounted for and released; `Drop` is a no-op.
    Released,
}

/// Single RAII token tracking one call's hold on a [`Route`] from before `engine.reserve` through
/// completion of its settle or void (including across async outbox retries). Owned by
/// `CloseGuard` so a task abort mid-reserve atomically promotes it into the compensating void's
/// active hold instead of dropping it early.
pub(crate) struct RouteHold {
    holds: Arc<RouteHolds>,
    route: Route,
    phase: HoldPhase,
}

impl RouteHold {
    /// Atomically moves this token from `Pending` to `Active` under the route-holds lock (zero
    /// gap between ledger admission/abort and active-hold tracking) and wakes waiters watching
    /// pending attempts so they can re-evaluate in memory.
    pub(crate) fn promote_to_active(mut self, held: Usd) -> RouteHold {
        let held_micro_usd = held.micro_usd();
        let pending_id = match self.phase {
            HoldPhase::Pending { id } => id,
            HoldPhase::Active { .. } | HoldPhase::Released => {
                tracing::error!(route = ?self.route, "promote_to_active called on non-pending RouteHold");
                return self;
            }
        };
        let pending_notify = {
            let mut map = crate::util::lock(&self.holds.map);
            match map.get_mut(&self.route) {
                Some(entry) => {
                    entry.remove_pending(pending_id);
                    entry.active_count += 1;
                    entry.active_micro_usd += u128::from(held_micro_usd);
                    Some(Arc::clone(&entry.pending_notify))
                }
                None => {
                    tracing::error!(
                        route = ?self.route,
                        pending_id,
                        "route hold state missing during promote_to_active"
                    );
                    None
                }
            }
        };
        if let Some(notify) = pending_notify {
            self.phase = HoldPhase::Active {
                micro_usd: held_micro_usd,
                overrun_settling: false,
            };
            notify.notify_waiters();
        } else {
            self.phase = HoldPhase::Released;
        }
        self
    }

    /// Marks this active cap hold as having completed with a stated cost above its hold, before
    /// Step 4 delivers the reply to the caller. Cleared automatically when Step 5 finishes
    /// (`finish`, `clear_overrun_settling`, or `Drop`).
    pub(crate) fn mark_overrun_settling(&mut self) {
        if !matches!(self.route, Route::Cap(_)) {
            return;
        }
        let HoldPhase::Active {
            overrun_settling, ..
        } = &mut self.phase
        else {
            return;
        };
        if *overrun_settling {
            return;
        }
        let mut map = crate::util::lock(&self.holds.map);
        if let Some(state) = map.get_mut(&self.route) {
            state.overrun_settling += 1;
            *overrun_settling = true;
        } else {
            tracing::error!(route = ?self.route, "route hold state missing during mark_overrun_settling");
        }
    }

    /// Releases the inline overrun-settling barrier (e.g. when `settle_now` encounters a down
    /// ledger and hands off to the outbox, or on task abort) so subsequent callers do not hang
    /// indefinitely waiting on an unreachable ledger.
    pub(crate) fn clear_overrun_settling(&mut self) {
        let HoldPhase::Active {
            overrun_settling, ..
        } = &mut self.phase
        else {
            return;
        };
        if !*overrun_settling {
            return;
        }
        *overrun_settling = false;
        let active_notify = {
            let mut map = crate::util::lock(&self.holds.map);
            let Some(state) = map.get_mut(&self.route) else {
                return;
            };
            state.sub_overrun_settling(self.route);
            let notify = Arc::clone(&state.active_notify);
            if state.is_idle() {
                map.remove(&self.route);
            }
            notify
        };
        active_notify.notify_waiters();
    }

    /// Completes this hold with the outcome of its ledger close.
    ///
    /// [`CloseOutcome::MayHaveFreed`] advances the hub-wide monotonic `release_seq`, updates
    /// `last_release_seq` for this route, and wakes waiters on `active_notify` to retry.
    /// [`CloseOutcome::NoHeadroomFreed`] removes the hold and wakes waiters on `active_notify` to
    /// re-evaluate without advancing `release_seq`.
    pub(crate) fn finish(mut self, outcome: CloseOutcome) {
        let phase = std::mem::replace(&mut self.phase, HoldPhase::Released);
        match phase {
            HoldPhase::Active {
                micro_usd,
                overrun_settling,
            } => {
                self.release_active(
                    micro_usd,
                    overrun_settling,
                    outcome == CloseOutcome::MayHaveFreed,
                );
            }
            HoldPhase::Pending { id } => self.release_pending(id),
            HoldPhase::Released => {}
        }
    }

    fn release_active(&self, held_micro_usd: u64, overrun_settling: bool, bump_release_seq: bool) {
        let active_notify = {
            let mut map = crate::util::lock(&self.holds.map);
            let next_seq = if bump_release_seq {
                Some(self.holds.release_seq.fetch_add(1, Ordering::SeqCst) + 1)
            } else {
                None
            };
            let Some(state) = map.get_mut(&self.route) else {
                return;
            };
            state.sub_active(self.route, held_micro_usd);
            if overrun_settling {
                state.sub_overrun_settling(self.route);
            }
            if let Some(seq) = next_seq {
                state.last_release_seq = seq;
            }
            let notify = Arc::clone(&state.active_notify);
            if state.is_idle() {
                map.remove(&self.route);
            }
            notify
        };
        active_notify.notify_waiters();
    }

    fn release_pending(&self, pending_id: u64) {
        let pending_notify = {
            let mut map = crate::util::lock(&self.holds.map);
            let Some(state) = map.get_mut(&self.route) else {
                return;
            };
            state.remove_pending(pending_id);
            let notify = Arc::clone(&state.pending_notify);
            if state.is_idle() {
                map.remove(&self.route);
            }
            notify
        };
        pending_notify.notify_waiters();
    }
}

impl Drop for RouteHold {
    fn drop(&mut self) {
        let phase = std::mem::replace(&mut self.phase, HoldPhase::Released);
        match phase {
            HoldPhase::Released => {}
            HoldPhase::Pending { id } => self.release_pending(id),
            // Conservative default: an active hold dropped without `finish(MayHaveFreed)` (e.g.
            // outbox dead / unwind) retires without claiming headroom was freed.
            HoldPhase::Active {
                micro_usd,
                overrun_settling,
            } => self.release_active(micro_usd, overrun_settling, false),
        }
    }
}

/// Keeps `RouteHoldState::waiters` exact even on early return or task abort, and prunes the map
/// entry once active holds, pending reserves, and waiters reach zero so `route_holds` never leaks.
struct WaiterGuard<'a> {
    holds: &'a RouteHolds,
    route: Route,
}

impl Drop for WaiterGuard<'_> {
    fn drop(&mut self) {
        let mut map = crate::util::lock(&self.holds.map);
        if let Some(state) = map.get_mut(&self.route) {
            match state.waiters.checked_sub(1) {
                Some(n) => state.waiters = n,
                None => {
                    tracing::error!(route = ?self.route, "budget waiter count underflow");
                    state.waiters = 0;
                }
            }
            if state.is_idle() {
                map.remove(&self.route);
            }
        }
    }
}

#[derive(Debug)]
pub(crate) enum OverrunWait {
    Ready,
    Cancelled,
    CancelPanicked(Box<dyn Any + Send>),
}

#[derive(Debug)]
pub(crate) enum WaitOutcome {
    Retry,
    Exhausted,
    Cancelled,
    CancelPanicked(Box<dyn Any + Send>),
}

fn effective_cap_micro(exhausted: Exhausted, weighed: Weighed) -> u128 {
    let cap = u128::from(exhausted.cap.micro_usd());
    if exhausted.limit == Limit::Allowance {
        cap + u128::from(weighed.past().map_or(0, Usd::micro_usd))
    } else {
        cap
    }
}

fn could_fit_without_unconfirmed(exhausted: Exhausted, weighed: Weighed) -> bool {
    if exhausted.limit == Limit::Overrun {
        return false;
    }
    let settled = u128::from(exhausted.settled.micro_usd());
    let asked = u128::from(exhausted.asked.micro_usd());
    settled + asked <= effective_cap_micro(exhausted, weighed)
}

fn could_fit_after_settle(
    exhausted: Exhausted,
    weighed: Weighed,
    reducible_micro_usd: u128,
) -> bool {
    if exhausted.limit == Limit::Overrun || reducible_micro_usd == 0 {
        return false;
    }
    let settled = u128::from(exhausted.settled.micro_usd());
    let unconfirmed = u128::from(exhausted.unconfirmed.micro_usd());
    let irreducible = unconfirmed.saturating_sub(reducible_micro_usd);
    let asked = u128::from(exhausted.asked.micro_usd());
    settled + irreducible + asked <= effective_cap_micro(exhausted, weighed)
}

fn log_irreducible_exhaustion(
    route: Route,
    exhausted: Exhausted,
    state: &RouteHoldState,
    cutoff_id: u64,
) {
    let (causal_pending_reserves, causal_pending_micro_usd) = state.causal_pending(cutoff_id);
    tracing::debug!(
        ?route,
        limit = exhausted.limit.name(),
        admission_day = %exhausted.day.date(),
        cap_micro_usd = exhausted.cap.micro_usd(),
        settled_micro_usd = exhausted.settled.micro_usd(),
        unconfirmed_micro_usd = exhausted.unconfirmed.micro_usd(),
        asked_micro_usd = exhausted.asked.micro_usd(),
        active_holds = state.active_count,
        active_micro_usd = state.active_micro_usd,
        causal_pending_reserves,
        causal_pending_micro_usd,
        "budget refusal judged irreducible"
    );
}

pub(crate) struct Hub {
    shared: Arc<Shared>,
    tx: mpsc::UnboundedSender<Envelope>,
    backoff: Backoff,
    seal_wait: Duration,
    /// The app's one overshoot: what a started job (`Spend::with_room`) may pass its allowance's limit by. It lives on the hub because every Spend
    /// of one ledger holds the hub, and the app states the number once, for the whole ledger.
    overshoot: Usd,
    clock: Clock,
    route_holds: Arc<RouteHolds>,
    #[cfg(feature = "fakes")]
    thread: std::sync::Mutex<Option<std::thread::JoinHandle<()>>>,
    /// Test hook (C62): parks ONE task at the first await after its call completed.
    #[cfg(feature = "fakes")]
    park: std::sync::Mutex<Option<Arc<Notify>>>,
}

impl Hub {
    /// Starts the outbox thread; `Err` when the OS refuses the thread.
    pub(crate) fn start(
        backoff: Backoff,
        seal_wait: Duration,
        overshoot: Usd,
        clock: Clock,
    ) -> Result<Arc<Hub>, std::io::Error> {
        let (tx, rx) = mpsc::unbounded_channel();
        let shared = Arc::new(Shared::default());
        let thread_shared = shared.clone();
        let handle = std::thread::Builder::new()
            .name("budget-outbox".into())
            .spawn(move || outbox_main(rx, thread_shared, backoff))?;
        #[cfg(not(feature = "fakes"))]
        drop(handle);
        Ok(Arc::new(Hub {
            shared,
            tx,
            backoff,
            seal_wait,
            overshoot,
            clock,
            route_holds: Arc::new(RouteHolds::default()),
            #[cfg(feature = "fakes")]
            thread: std::sync::Mutex::new(Some(handle)),
            #[cfg(feature = "fakes")]
            park: std::sync::Mutex::new(None),
        }))
    }

    /// How long a cap's end waits for its own in-flight calls.
    pub(crate) fn seal_wait(&self) -> Duration {
        self.seal_wait
    }

    /// How far past a limit a call inside a started job may go.
    pub(crate) fn overshoot(&self) -> Usd {
        self.overshoot
    }

    /// The injected clock: every elapsed-time figure budget reports comes from it, never from a
    /// second source of time.
    pub(crate) fn clock(&self) -> &Clock {
        &self.clock
    }

    /// Hub-wide monotonic release counter (test/contract inspection).
    #[cfg(any(all(test, feature = "fakes"), feature = "contract-suite"))]
    pub(crate) fn release_seq(&self) -> u64 {
        self.route_holds.release_seq()
    }

    #[cfg(any(all(test, feature = "fakes"), feature = "contract-suite"))]
    pub(crate) fn route_holds_len(&self) -> usize {
        crate::util::lock(&self.route_holds.map).len()
    }

    /// If an earlier call on this cap or any ancestor cap in `caps` already completed with a
    /// stated cost above its hold and its initial inline `engine.settle` is still in flight, waits
    /// for those settle attempts to finish before this `AtTheLimit` call asks the ledger to
    /// reserve or check room. Prevents sequential `pay()`, nested `with_cap()`, `with_room()`, and
    /// `reserve_purchase()` calls from racing ahead of async Step 5 settlement and spending past
    /// an overrun cap.
    pub(crate) async fn wait_for_overrun_settle(
        &self,
        route: Route,
        caps: &[Arc<CapCount>],
        cancel: &CancelCheck,
    ) -> OverrunWait {
        if !matches!(route, Route::Cap(_)) {
            return OverrunWait::Ready;
        }
        loop {
            let found = {
                let mut map = crate::util::lock(&self.route_holds.map);
                let mut target: Option<(Route, Arc<Notify>)> = None;
                for cap in caps {
                    let cap_route = Route::Cap(cap.meter());
                    if let Some(state) = map.get_mut(&cap_route) {
                        if state.overrun_settling > 0 {
                            state.waiters += 1;
                            target = Some((cap_route, Arc::clone(&state.active_notify)));
                            break;
                        }
                    }
                }
                if target.is_none() {
                    if let Some(state) = map.get_mut(&route) {
                        if state.overrun_settling > 0 {
                            state.waiters += 1;
                            target = Some((route, Arc::clone(&state.active_notify)));
                        }
                    }
                }
                target
            };
            let Some((wait_route, active_notify)) = found else {
                return OverrunWait::Ready;
            };
            let _guard = WaiterGuard {
                holds: &self.route_holds,
                route: wait_route,
            };

            loop {
                let mut active_notified = std::pin::pin!(active_notify.notified());
                active_notified.as_mut().enable();

                match catch_unwind(AssertUnwindSafe(|| cancel.cancelled())) {
                    Ok(true) => return OverrunWait::Cancelled,
                    Ok(false) => {}
                    Err(p) => return OverrunWait::CancelPanicked(p),
                }

                {
                    let map = crate::util::lock(&self.route_holds.map);
                    let still_settling = map
                        .get(&wait_route)
                        .is_some_and(|state| state.overrun_settling > 0);
                    if !still_settling {
                        break;
                    }
                }

                let cancel_wait = std::pin::pin!(cancel.wait_cancelled());
                match select(active_notified, cancel_wait).await {
                    Either::Left(_) | Either::Right(_) => {}
                }
            }
        }
    }

    /// Marks an in-flight `engine.reserve` attempt on `route` before the RPC begins and snapshots
    /// this route's current `last_release_seq`. Keeping the returned [`RouteHold`] inside
    /// `CloseGuard` pins the route state across the RPC so concurrent releases are never lost to
    /// map pruning and task aborts promote directly into a tracked compensating void.
    pub(crate) fn begin_pending_reserve(&self, route: Route, held: Usd) -> (RouteHold, u64) {
        self.route_holds
            .begin_pending_reserve(route, held.micro_usd())
    }

    /// Wakes every task waiting for temporary in-flight holds to settle (called on cancel/drop so
    /// a cancelled Spend never waits for a slow sibling call).
    pub(crate) fn wake_all_route_waiters(&self) {
        let notifies: Vec<Arc<Notify>> = crate::util::lock(&self.route_holds.map)
            .values()
            .map(|s| Arc::clone(&s.active_notify))
            .collect();
        for notify in notifies {
            notify.notify_waiters();
        }
    }

    /// Consumes the caller's own refused pending [`RouteHold`] and decides whether live active
    /// holds or causally earlier pending reserves (`id <= cutoff_id`) on the same route could free
    /// enough room to admit this call.
    ///
    /// - Never returns `Retry` solely because a sibling pending reserve dropped: pending
    ///   resolutions wake waiters to re-evaluate in memory without issuing ledger RPCs.
    /// - Only an actual headroom-freeing close (`last_release_seq > release_before`) produces
    ///   `WaitOutcome::Retry`.
    /// - When headroom is exhausted by permanent closed `Unknown` holds (no active holds and no
    ///   causal pending reserves left), all concurrent waiters terminate immediately with
    ///   `WaitOutcome::Exhausted` and zero extra RPCs.
    pub(crate) async fn wait_for_room(
        &self,
        mut refused_hold: RouteHold,
        release_before: u64,
        exhausted: Exhausted,
        weighed: Weighed,
        cancel: &CancelCheck,
    ) -> WaitOutcome {
        let route = refused_hold.route;
        let pending_id = match std::mem::replace(&mut refused_hold.phase, HoldPhase::Released) {
            HoldPhase::Pending { id } => Some(id),
            HoldPhase::Active {
                micro_usd,
                overrun_settling,
            } => {
                tracing::error!(?route, "wait_for_room received an Active hold instead of Pending");
                refused_hold.release_active(micro_usd, overrun_settling, false);
                None
            }
            HoldPhase::Released => None,
        };

        enum Init<'a> {
            Done(WaitOutcome, Option<Arc<Notify>>),
            Wait {
                cutoff_id: u64,
                active_notify: Arc<Notify>,
                pending_notify: Arc<Notify>,
                _guard: WaiterGuard<'a>,
            },
        }

        let init = {
            let mut map = crate::util::lock(&self.route_holds.map);
            let cutoff_id = self.route_holds.next_pending_id.load(Ordering::SeqCst);
            match map.get_mut(&route) {
                Some(state) => {
                    if let Some(id) = pending_id {
                        state.remove_pending(id);
                    }
                    let pending_notify = Arc::clone(&state.pending_notify);
                    let outcome = if state.last_release_seq > release_before {
                        Some(if could_fit_without_unconfirmed(exhausted, weighed) {
                            WaitOutcome::Retry
                        } else {
                            log_irreducible_exhaustion(route, exhausted, state, cutoff_id);
                            WaitOutcome::Exhausted
                        })
                    } else {
                        let (_, causal_pending) = state.causal_pending(cutoff_id);
                        let reducible = state.active_micro_usd + causal_pending;
                        if could_fit_after_settle(exhausted, weighed, reducible) {
                            None
                        } else {
                            log_irreducible_exhaustion(route, exhausted, state, cutoff_id);
                            Some(WaitOutcome::Exhausted)
                        }
                    };
                    match outcome {
                        Some(out) => {
                            if state.is_idle() {
                                map.remove(&route);
                            }
                            Init::Done(out, Some(pending_notify))
                        }
                        None => {
                            state.waiters += 1;
                            Init::Wait {
                                cutoff_id,
                                active_notify: Arc::clone(&state.active_notify),
                                pending_notify,
                                _guard: WaiterGuard {
                                    holds: &self.route_holds,
                                    route,
                                },
                            }
                        }
                    }
                }
                None => {
                    tracing::error!(?route, "route hold state missing while retiring pending reserve");
                    if self.route_holds.release_seq.load(Ordering::SeqCst) > release_before
                        && could_fit_without_unconfirmed(exhausted, weighed)
                    {
                        Init::Done(WaitOutcome::Retry, None)
                    } else {
                        Init::Done(WaitOutcome::Exhausted, None)
                    }
                }
            }
        };

        let (cutoff_id, active_notify, pending_notify, _guard) = match init {
            Init::Done(outcome, pending_notify) => {
                if let Some(notify) = pending_notify {
                    notify.notify_waiters();
                }
                return outcome;
            }
            Init::Wait {
                cutoff_id,
                active_notify,
                pending_notify,
                _guard,
            } => {
                pending_notify.notify_waiters();
                (cutoff_id, active_notify, pending_notify, _guard)
            }
        };

        loop {
            let mut active_notified = std::pin::pin!(active_notify.notified());
            active_notified.as_mut().enable();
            // Heap-pinned so `drop(pending_notified)` immediately unlinks this task from
            // `pending_notify` before parking when active holds alone justify waiting.
            let mut pending_notified = Box::pin(pending_notify.notified());
            pending_notified.as_mut().enable();

            match catch_unwind(AssertUnwindSafe(|| cancel.cancelled())) {
                Ok(true) => return WaitOutcome::Cancelled,
                Ok(false) => {}
                Err(p) => return WaitOutcome::CancelPanicked(p),
            }

            let watch_pending = {
                let map = crate::util::lock(&self.route_holds.map);
                let Some(state) = map.get(&route) else {
                    return WaitOutcome::Exhausted;
                };
                if state.last_release_seq > release_before {
                    return if could_fit_without_unconfirmed(exhausted, weighed) {
                        WaitOutcome::Retry
                    } else {
                        log_irreducible_exhaustion(route, exhausted, state, cutoff_id);
                        WaitOutcome::Exhausted
                    };
                }
                if could_fit_after_settle(exhausted, weighed, state.active_micro_usd) {
                    false
                } else {
                    let (_, causal_pending) = state.causal_pending(cutoff_id);
                    let reducible = state.active_micro_usd + causal_pending;
                    if could_fit_after_settle(exhausted, weighed, reducible) {
                        true
                    } else {
                        log_irreducible_exhaustion(route, exhausted, state, cutoff_id);
                        return WaitOutcome::Exhausted;
                    }
                }
            };

            let cancel_wait = std::pin::pin!(cancel.wait_cancelled());
            if watch_pending {
                let hold_or_pending = std::pin::pin!(select(active_notified, pending_notified));
                match select(hold_or_pending, cancel_wait).await {
                    Either::Left(_) | Either::Right(_) => {}
                }
            } else {
                drop(pending_notified);
                match select(active_notified, cancel_wait).await {
                    Either::Left(_) | Either::Right(_) => {}
                }
            }
        }
    }

    /// Hands a reservation close (`Settle` or `Void`) and its required [`RouteHold`] to the outbox,
    /// counting it BEFORE the caller releases its in-flight token. `Err` returns both the item and
    /// the hold when the outbox thread is gone.
    pub(crate) fn submit_close(
        &self,
        engine: Arc<dyn Engine>,
        item: PendingClose,
        hold: RouteHold,
    ) -> Result<(), Box<(PendingClose, RouteHold)>> {
        self.submit_raw(engine, item, Some(hold)).map_err(|err| {
            let (item, hold) = *err;
            let Some(hold) = hold else {
                unreachable!("submit_close always sends Some(hold)");
            };
            Box::new((item, hold))
        })
    }

    /// Hands a cap `Seal` to the outbox (a seal owns no reservation hold).
    pub(crate) fn submit_seal(
        &self,
        engine: Arc<dyn Engine>,
        meter: MeterId,
    ) -> Result<(), PendingClose> {
        self.submit_raw(engine, PendingClose::Seal { meter }, None)
            .map_err(|err| err.0)
    }

    /// Contract-suite hook for submitting synthetic `PendingClose` items directly to the outbox
    /// without a `Spend::pay` reservation hold (e.g. C41 conflict / unknown-reservation tests).
    #[cfg(feature = "contract-suite")]
    pub(crate) fn submit_for_test(
        &self,
        engine: Arc<dyn Engine>,
        item: PendingClose,
    ) -> Result<(), PendingClose> {
        self.submit_raw(engine, item, None).map_err(|err| err.0)
    }

    fn submit_raw(
        &self,
        engine: Arc<dyn Engine>,
        item: PendingClose,
        hold: Option<RouteHold>,
    ) -> Result<(), Box<(PendingClose, Option<RouteHold>)>> {
        let counter = self.shared.counter(&item);
        counter.fetch_add(1, Ordering::SeqCst);
        match self.tx.send(Envelope::Close { engine, item, hold }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::SendError(env)) => {
                counter.fetch_sub(1, Ordering::SeqCst);
                match env {
                    Envelope::Close { item, hold, .. } => Err(Box::new((item, hold))),
                    #[cfg(feature = "fakes")]
                    Envelope::Kill => unreachable!("only Hub::kill_outbox sends Kill"),
                }
            }
        }
    }

    /// A close that nobody can ever run (the outbox is gone and the runtime that would re-submit it
    /// inline is dying): counted as pending FOR GOOD, so `flush` reports it instead of saying all is
    /// settled. The row stays open for the app's sweep.
    pub(crate) fn orphan(&self, item: &PendingClose) {
        self.shared.orphan_counter(item).fetch_add(1, Ordering::SeqCst);
        self.shared.notify.notify_waiters();
    }

    /// Test hook: the sweep took over the orphaned rows, so `flush` stops reporting them.
    #[cfg(feature = "contract-suite")]
    pub(crate) fn forgive_orphans(&self) {
        for c in [&self.shared.orphan_settles, &self.shared.orphan_voids, &self.shared.orphan_seals] {
            c.store(0, Ordering::SeqCst);
        }
        self.shared.notify.notify_waiters();
    }

    /// The hand-off found the outbox gone: the task re-submits inline, on its own runtime, until
    /// the ledger answers (or stops on a terminal bug fault).
    pub(crate) async fn close_inline(&self, engine: &dyn Engine, item: PendingClose) -> CloseOutcome {
        retry_close(engine, item, self.backoff).await
    }

    pub(crate) async fn flush(&self, within: Duration) -> Result<(), Pending> {
        let drained = async {
            loop {
                let mut notified = Box::pin(self.shared.notify.notified());
                notified.as_mut().enable();
                let p = self.shared.snapshot();
                if p.in_flight == 0 && p.settles == 0 && p.voids == 0 && p.seals == 0 {
                    return;
                }
                notified.await;
            }
        };
        match tokio::time::timeout(within, drained).await {
            Ok(()) => Ok(()),
            Err(_elapsed) => Err(self.shared.snapshot()),
        }
    }

    #[cfg(feature = "fakes")]
    pub(crate) fn pending(&self) -> Pending {
        self.shared.snapshot()
    }

    /// Test hook for C51(g): ends the outbox thread, then waits for it to exit.
    #[cfg(feature = "fakes")]
    pub(crate) fn kill_outbox(&self) {
        match self.tx.send(Envelope::Kill) {
            Ok(()) | Err(_) => {}
        }
        let handle = crate::util::lock(&self.thread).take();
        if let Some(h) = handle {
            match h.join() {
                Ok(()) | Err(_) => {}
            }
        }
    }

    /// The outbox thread's name (C41).
    #[cfg(feature = "contract-suite")]
    pub(crate) fn outbox_thread_name(&self) -> Option<String> {
        crate::util::lock(&self.thread)
            .as_ref()
            .and_then(|h| h.thread().name().map(str::to_owned))
    }

    /// Arms the park hook; the returned `Notify` fires when a task parks.
    #[cfg(feature = "contract-suite")]
    pub(crate) fn arm_park(&self) -> Arc<Notify> {
        let n = Arc::new(Notify::new());
        *crate::util::lock(&self.park) = Some(n.clone());
        n
    }

    /// Called by the paid-call task right after the call completed and its cost was stored. When
    /// armed, signals and never returns, so the test can abort the task exactly there.
    #[cfg(feature = "fakes")]
    pub(crate) async fn park_after_complete(&self) {
        let armed = crate::util::lock(&self.park).take();
        if let Some(n) = armed {
            n.notify_one();
            std::future::pending::<()>().await;
        }
    }

    /// True once the outbox thread has exited.
    #[cfg(feature = "contract-suite")]
    pub(crate) fn outbox_gone(&self) -> bool {
        self.tx.is_closed()
    }
}

fn outbox_main(mut rx: mpsc::UnboundedReceiver<Envelope>, shared: Arc<Shared>, backoff: Backoff) {
    // A settle may need a NEW connection, and a connection needs an IO driver: under `pg` the
    // outbox runtime has one. (Time alone is enough for the fake, which has no sockets.)
    let mut builder = tokio::runtime::Builder::new_current_thread();
    builder.enable_time();
    #[cfg(feature = "pg")]
    builder.enable_io();
    let rt = match builder.build() {
        Ok(rt) => rt,
        Err(e) => {
            tracing::error!(error = %e, "budget outbox runtime failed to build; rows are left to the sweep");
            return;
        }
    };
    rt.block_on(async move {
        let active = Arc::new((AtomicUsize::new(0), Notify::new()));
        while let Some(env) = rx.recv().await {
            let (engine, item, hold) = match env {
                Envelope::Close { engine, item, hold } => (engine, item, hold),
                #[cfg(feature = "fakes")]
                Envelope::Kill => return,
            };
            active.0.fetch_add(1, Ordering::SeqCst);
            let (active, shared) = (active.clone(), shared.clone());
            tokio::spawn(async move {
                let counter = shared.counter(&item);
                let outcome = retry_close(&*engine, item, backoff).await;
                // Complete `RouteHold` ONLY after `retry_close` finishes (bumping `release_seq`
                // only when headroom may have been freed), and BEFORE decrementing the flush
                // counter so `flush()` also observes `route_holds` drained.
                if let Some(hold) = hold {
                    hold.finish(outcome);
                }
                counter.fetch_sub(1, Ordering::SeqCst);
                shared.notify.notify_waiters();
                active.0.fetch_sub(1, Ordering::SeqCst);
                active.1.notify_waiters();
            });
        }
        // Every sender is gone; a permanently failing item keeps the thread alive on purpose.
        loop {
            let mut notified = Box::pin(active.1.notified());
            notified.as_mut().enable();
            if active.0.load(Ordering::SeqCst) == 0 {
                break;
            }
            notified.await;
        }
    });
}

/// Re-submits one close until the ledger answers. A settle, a void or a seal ends on a typed
/// answer, or on a fault that `is_bug()`: that never succeeds on retry (budget-detail (21)), so it
/// is logged at error and stopped on. The row stays counted at its hold (a meter stays open) until
/// the app's sweep closes it Unknown or seals it Swept (budget-detail (22)). Every other fault is
/// retried forever at the backoff.
///
/// Returns [`CloseOutcome::MayHaveFreed`] only when the ledger committed an outcome that may have
/// freed headroom; returns [`CloseOutcome::NoHeadroomFreed`] for `Unknown` closes, `Tombstoned` /
/// `NotYours` voids, seals, and terminal bug exits left for the sweep.
async fn retry_close(engine: &dyn Engine, item: PendingClose, backoff: Backoff) -> CloseOutcome {
    let mut attempt: u32 = 0;
    match item {
        PendingClose::Settle { ticket, actual } => loop {
            match engine.settle(&ticket, actual).await {
                Ok(settlement) => return CloseOutcome::of_settle(settlement),
                Err(e @ (SettleError::Conflict { .. } | SettleError::UnknownReservation(_))) => {
                    tracing::error!(?e, "settle answered with a bug; dropped, never retried");
                    return CloseOutcome::NoHeadroomFreed;
                }
                Err(SettleError::Ledger(fault)) => {
                    if fault.is_bug() {
                        tracing::error!(
                            ?fault,
                            "settle answered with a bug fault; stopped, never retried, the sweep closes the row"
                        );
                        return CloseOutcome::NoHeadroomFreed;
                    }
                    tokio::time::sleep(backoff.delay(attempt)).await;
                    attempt = attempt.saturating_add(1);
                }
            }
        },
        PendingClose::Void {
            id,
            hold,
            route,
            proof,
        } => loop {
            match engine.void(id, hold, &route, proof).await {
                Ok(voided) => return CloseOutcome::of_void(voided),
                Err(fault) => {
                    if fault.is_bug() {
                        tracing::error!(
                            ?fault,
                            "void answered with a bug fault; stopped, never retried, the sweep closes the row"
                        );
                        return CloseOutcome::NoHeadroomFreed;
                    }
                    tokio::time::sleep(backoff.delay(attempt)).await;
                    attempt = attempt.saturating_add(1);
                }
            }
        },
        PendingClose::Seal { meter } => loop {
            match engine.seal(meter).await {
                Ok(_) => return CloseOutcome::NoHeadroomFreed,
                Err(fault) => {
                    if fault.is_bug() {
                        tracing::error!(
                            ?fault,
                            "seal answered with a bug fault; stopped, never retried, the sweep seals the meter"
                        );
                        return CloseOutcome::NoHeadroomFreed;
                    }
                    tokio::time::sleep(backoff.delay(attempt)).await;
                    attempt = attempt.saturating_add(1);
                }
            }
        },
    }
}

#[cfg(all(test, feature = "fakes"))]
mod tests {
    use super::*;
    use crate::ids::{AmbientPayer, Day};

    fn test_route(name: &str) -> Route {
        Route::Ambient(AmbientPayer::from_test_name(name))
    }

    fn test_hub() -> Arc<Hub> {
        let clock = Clock::from_fn(chrono::Utc::now);
        let backoff = Backoff::from_millis(1, 4);
        match Hub::start(backoff, Duration::from_millis(50), Usd::ZERO, clock) {
            Ok(hub) => hub,
            Err(e) => panic!("failed to start test hub: {e}"),
        }
    }

    fn exhausted_unknown(cap: u64, unconfirmed: u64, asked: u64) -> Exhausted {
        let u = |v| match Usd::from_micro_usd(v) {
            Ok(x) => x,
            Err(e) => panic!("valid micro_usd {v}: {e}"),
        };
        Exhausted {
            day: Day::of(chrono::Utc::now()),
            limit: Limit::Meter,
            cap: u(cap),
            settled: Usd::ZERO,
            unconfirmed: u(unconfirmed),
            asked: u(asked),
        }
    }

    #[test]
    fn close_outcome_of_settle_only_frees_when_charge_beats_hold() {
        let u = |v| match Usd::from_micro_usd(v) {
            Ok(x) => x,
            Err(e) => panic!("valid micro_usd {v}: {e}"),
        };

        // Closed with stated amount: frees headroom iff cost < held.
        assert_eq!(
            CloseOutcome::of_settle(Settlement::Closed {
                held: u(100),
                charged: Charged::Amount(u(99)),
            }),
            CloseOutcome::MayHaveFreed
        );
        assert_eq!(
            CloseOutcome::of_settle(Settlement::Closed {
                held: u(100),
                charged: Charged::Amount(u(0)),
            }),
            CloseOutcome::MayHaveFreed
        );
        assert_eq!(
            CloseOutcome::of_settle(Settlement::Closed {
                held: u(100),
                charged: Charged::Amount(u(100)),
            }),
            CloseOutcome::NoHeadroomFreed
        );
        assert_eq!(
            CloseOutcome::of_settle(Settlement::Closed {
                held: u(100),
                charged: Charged::Amount(u(150)),
            }),
            CloseOutcome::NoHeadroomFreed
        );

        // Corrected from Unknown: frees headroom iff charged < was_unknown_at.
        assert_eq!(
            CloseOutcome::of_settle(Settlement::Corrected {
                was_unknown_at: u(100),
                charged: u(40),
            }),
            CloseOutcome::MayHaveFreed
        );
        assert_eq!(
            CloseOutcome::of_settle(Settlement::Corrected {
                was_unknown_at: u(100),
                charged: u(100),
            }),
            CloseOutcome::NoHeadroomFreed
        );
        assert_eq!(
            CloseOutcome::of_settle(Settlement::Corrected {
                was_unknown_at: u(100),
                charged: u(120),
            }),
            CloseOutcome::NoHeadroomFreed
        );

        // Lost-reply retries return AlreadyClosed without held amount: keep MayHaveFreed for Amount.
        assert_eq!(
            CloseOutcome::of_settle(Settlement::AlreadyClosed {
                charged: Charged::Amount(u(100)),
            }),
            CloseOutcome::MayHaveFreed
        );

        // Rule U: Unknown never frees headroom.
        assert_eq!(
            CloseOutcome::of_settle(Settlement::Closed {
                held: u(100),
                charged: Charged::Unknown,
            }),
            CloseOutcome::NoHeadroomFreed
        );
        assert_eq!(
            CloseOutcome::of_settle(Settlement::AlreadyClosed {
                charged: Charged::Unknown,
            }),
            CloseOutcome::NoHeadroomFreed
        );
    }

    #[test]
    fn route_holds_u128_never_saturates_large_pending_or_active_sums() {
        let holds = Arc::new(RouteHolds::default());
        let route = test_route("u128-overflow");
        let max_usd = match Usd::from_micro_usd(i64::MAX as u64) {
            Ok(v) => v,
            Err(e) => panic!("i64::MAX is a valid Usd: {e}"),
        };

        // Four i64::MAX holds exceed u64::MAX (4 * (2^63 - 1) > 2^64 - 1).
        let (h1, _) = holds.begin_pending_reserve(route, max_usd.micro_usd());
        let (h2, _) = holds.begin_pending_reserve(route, max_usd.micro_usd());
        let (h3, _) = holds.begin_pending_reserve(route, max_usd.micro_usd());
        let (h4, _) = holds.begin_pending_reserve(route, max_usd.micro_usd());

        {
            let map = crate::util::lock(&holds.map);
            let Some(state) = map.get(&route) else {
                panic!("route state must exist while pending holds are live");
            };
            let cutoff = holds.next_pending_id.load(Ordering::SeqCst);
            let (cnt, sum) = state.causal_pending(cutoff);
            assert_eq!(cnt, 4);
            assert_eq!(sum, 4u128 * u128::from(i64::MAX as u64));
        }

        let a1 = h1.promote_to_active(max_usd);
        let a2 = h2.promote_to_active(max_usd);
        let a3 = h3.promote_to_active(max_usd);
        let a4 = h4.promote_to_active(max_usd);
        {
            let map = crate::util::lock(&holds.map);
            let Some(state) = map.get(&route) else {
                panic!("route state must exist while active holds are live");
            };
            assert_eq!(state.active_count, 4);
            assert_eq!(state.active_micro_usd, 4u128 * u128::from(i64::MAX as u64));
        }

        a1.finish(CloseOutcome::MayHaveFreed);
        a2.finish(CloseOutcome::MayHaveFreed);
        a3.finish(CloseOutcome::NoHeadroomFreed);
        a4.finish(CloseOutcome::MayHaveFreed);
        assert!(crate::util::lock(&holds.map).is_empty());
        assert_eq!(holds.release_seq(), 3, "only MayHaveFreed bumps release_seq");
    }

    #[test]
    fn route_hold_state_prune_and_recreate_is_monotone_no_aba() {
        let holds = Arc::new(RouteHolds::default());
        let route = test_route("aba-monotone");
        let usd_100 = match Usd::from_micro_usd(100) {
            Ok(v) => v,
            Err(e) => panic!("{e}"),
        };

        let (p1, seq_before_1) = holds.begin_pending_reserve(route, 100);
        assert_eq!(seq_before_1, 0);
        let a1 = p1.promote_to_active(usd_100);
        a1.finish(CloseOutcome::MayHaveFreed);
        // Entry was pruned when idle.
        assert!(crate::util::lock(&holds.map).is_empty());
        assert_eq!(holds.release_seq(), 1);

        // Recreate entry for the same route: last_release_seq MUST start at 1 (never 0).
        let (p2, seq_before_2) = holds.begin_pending_reserve(route, 100);
        assert_eq!(seq_before_2, 1, "recreated RouteHoldState must never reset last_release_seq to 0");
        drop(p2);
        assert!(crate::util::lock(&holds.map).is_empty());
    }

    #[tokio::test]
    async fn waiter_ignores_non_causal_later_pending_and_exits_exhausted() {
        let hub = test_hub();
        let route = test_route("causal-cutoff");
        let usd_100 = match Usd::from_micro_usd(100) {
            Ok(v) => v,
            Err(e) => panic!("{e}"),
        };

        // Earlier pending reserve (id=1) and our own reserve (id=2).
        let (earlier, _) = hub.begin_pending_reserve(route, usd_100);
        let (ours, release_before) = hub.begin_pending_reserve(route, usd_100);

        let hub2 = hub.clone();
        let waiter = tokio::spawn(async move {
            hub2.wait_for_room(
                ours,
                release_before,
                exhausted_unknown(100, 100, 100),
                Weighed::AtTheLimit,
                &CancelCheck::never(),
            )
            .await
        });

        // Give waiter a moment to park on `earlier` (id=1 <= cutoff=2).
        tokio::time::sleep(Duration::from_millis(15)).await;

        // A NEW pending reserve arrives AFTER waiter captured cutoff=2 (id=3 > 2).
        let (_later_non_causal, _) = hub.begin_pending_reserve(route, usd_100);

        // Now `earlier` (id=1) fails and drops: waiter MUST exit with Exhausted immediately
        // even though `_later_non_causal` (id=3) is still pending!
        drop(earlier);

        let outcome = match tokio::time::timeout(Duration::from_secs(2), waiter).await {
            Ok(Ok(out)) => out,
            other => panic!("waiter hung on non-causal pending reserve: {other:?}"),
        };
        assert!(
            matches!(outcome, WaitOutcome::Exhausted),
            "expected WaitOutcome::Exhausted when causal pending resolved"
        );
    }

    #[tokio::test]
    async fn overrun_settling_waits_for_finish_or_clear_and_cleans_up_on_drop() {
        let hub = test_hub();
        let parent_meter = MeterId::mint();
        let child_meter = MeterId::mint();
        let route = Route::Cap(parent_meter);
        let child_route = Route::Cap(child_meter);
        let parent_caps = vec![Arc::new(CapCount::for_meter(parent_meter))];
        let child_caps = vec![
            Arc::new(CapCount::for_meter(parent_meter)),
            Arc::new(CapCount::for_meter(child_meter)),
        ];
        let usd_100 = match Usd::from_micro_usd(100) {
            Ok(v) => v,
            Err(e) => panic!("{e}"),
        };

        // Fast path: returns Ready immediately when no overrun settle is in flight (and for ambient).
        assert!(matches!(
            hub.wait_for_overrun_settle(route, &parent_caps, &CancelCheck::never()).await,
            OverrunWait::Ready
        ));
        assert!(matches!(
            hub.wait_for_overrun_settle(test_route("ambient-overrun"), &[], &CancelCheck::never()).await,
            OverrunWait::Ready
        ));

        // 1. Waiter on BOTH parent cap and nested child cap blocks while parent overrun_settling
        //    is active, and both wake on parent finish().
        let (p1, _) = hub.begin_pending_reserve(route, usd_100);
        let mut a1 = p1.promote_to_active(usd_100);
        a1.mark_overrun_settling();

        let hub_w1 = hub.clone();
        let parent_caps_w1 = parent_caps.clone();
        let mut w1 = tokio::spawn(async move {
            hub_w1
                .wait_for_overrun_settle(route, &parent_caps_w1, &CancelCheck::never())
                .await
        });
        let hub_child = hub.clone();
        let child_caps_w = child_caps.clone();
        let mut w_child = tokio::spawn(async move {
            hub_child
                .wait_for_overrun_settle(child_route, &child_caps_w, &CancelCheck::never())
                .await
        });
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut w1).await.is_err(),
            "parent waiter must park while inline overrun settle is in flight"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(25), &mut w_child).await.is_err(),
            "child cap waiter must park while ancestor overrun settle is in flight"
        );
        a1.finish(CloseOutcome::MayHaveFreed);
        let res1 = match tokio::time::timeout(Duration::from_secs(2), w1).await {
            Ok(Ok(out)) => out,
            other => panic!("waiter must wake on finish: {other:?}"),
        };
        assert!(matches!(res1, OverrunWait::Ready));
        let res_child = match tokio::time::timeout(Duration::from_secs(2), w_child).await {
            Ok(Ok(out)) => out,
            other => panic!("child cap waiter must wake on ancestor finish: {other:?}"),
        };
        assert!(matches!(res_child, OverrunWait::Ready));
        assert!(crate::util::lock(&hub.route_holds.map).is_empty());

        // 2. clear_overrun_settling() (used on ledger-down outbox handoff) wakes waiter while
        //    the Active hold itself remains tracked for the outbox retry.
        let (p2, _) = hub.begin_pending_reserve(route, usd_100);
        let mut a2 = p2.promote_to_active(usd_100);
        a2.mark_overrun_settling();
        let hub_w2 = hub.clone();
        let parent_caps_w2 = parent_caps.clone();
        let w2 = tokio::spawn(async move {
            hub_w2
                .wait_for_overrun_settle(route, &parent_caps_w2, &CancelCheck::never())
                .await
        });
        tokio::time::sleep(Duration::from_millis(15)).await;
        a2.clear_overrun_settling();
        let res2 = match tokio::time::timeout(Duration::from_secs(2), w2).await {
            Ok(Ok(out)) => out,
            other => panic!("waiter must wake on clear_overrun_settling: {other:?}"),
        };
        assert!(matches!(res2, OverrunWait::Ready));
        assert_eq!(hub.route_holds_len(), 1, "active hold stays pinned until outbox finishes");
        drop(a2);
        assert!(crate::util::lock(&hub.route_holds.map).is_empty());

        // 3. Dropping an overrun-settling hold (e.g. task abort) also wakes waiters and prunes state.
        let (p3, _) = hub.begin_pending_reserve(route, usd_100);
        let mut a3 = p3.promote_to_active(usd_100);
        a3.mark_overrun_settling();
        let hub_w3 = hub.clone();
        let w3 = tokio::spawn(async move {
            hub_w3
                .wait_for_overrun_settle(route, &parent_caps, &CancelCheck::never())
                .await
        });
        tokio::time::sleep(Duration::from_millis(15)).await;
        drop(a3);
        let res3 = match tokio::time::timeout(Duration::from_secs(2), w3).await {
            Ok(Ok(out)) => out,
            other => panic!("waiter must wake on Drop: {other:?}"),
        };
        assert!(matches!(res3, OverrunWait::Ready));
        assert!(crate::util::lock(&hub.route_holds.map).is_empty());
    }

    #[tokio::test]
    async fn wait_for_room_wakes_on_custom_cancel_check_from_fn() {
        use std::sync::atomic::AtomicBool;
        let hub = test_hub();
        let route = test_route("custom-cancel-from-fn");
        let usd_100 = match Usd::from_micro_usd(100) {
            Ok(v) => v,
            Err(e) => panic!("{e}"),
        };
        let (p_active, _) = hub.begin_pending_reserve(route, usd_100);
        let _active = p_active.promote_to_active(usd_100);
        let (ours, release_before) = hub.begin_pending_reserve(route, usd_100);

        let cancelled = Arc::new(AtomicBool::new(false));
        let cancelled_ref = Arc::clone(&cancelled);
        let cancel = CancelCheck::from_fn(move || cancelled_ref.load(Ordering::SeqCst));

        let hub2 = hub.clone();
        let waiter = tokio::spawn(async move {
            hub2.wait_for_room(
                ours,
                release_before,
                exhausted_unknown(100, 100, 100),
                Weighed::AtTheLimit,
                &cancel,
            )
            .await
        });
        tokio::time::sleep(Duration::from_millis(15)).await;
        cancelled.store(true, Ordering::SeqCst);

        let outcome = match tokio::time::timeout(Duration::from_secs(2), waiter).await {
            Ok(Ok(out)) => out,
            other => panic!("wait_for_room hung on CancelCheck::from_fn: {other:?}"),
        };
        assert!(
            matches!(outcome, WaitOutcome::Cancelled),
            "expected WaitOutcome::Cancelled on custom CancelCheck::from_fn"
        );
    }
}
