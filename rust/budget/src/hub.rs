//! The in-process half of "a known cost is never dropped": the in-flight counters, the per-cap
//! counter a cap's end waits on, and the outbox that re-submits every failed settle, void or seal.
//!
//! The outbox runs on an OS thread and a current-thread runtime THE HUB owns, so it outlives
//! whatever runtime built the ledger or runs a call (DETAIL, Engine; C41, C51).

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, Notify};

use crate::config::{Backoff, Clock, Pending};
use crate::engine::{Engine, PendingClose, SettleError};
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
/// over: what the cap's end waits on before it seals.
#[derive(Default)]
pub(crate) struct CapCount {
    n: AtomicU64,
    notify: Notify,
}

impl CapCount {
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
    },
    /// Test hook: the outbox thread exits at once (C51g).
    #[cfg(feature = "fakes")]
    Kill,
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

    /// Hands an item to the outbox, counting it BEFORE the caller releases its in-flight token.
    /// `Err` gives the item back when the outbox thread is gone.
    pub(crate) fn submit(
        &self,
        engine: Arc<dyn Engine>,
        item: PendingClose,
    ) -> Result<(), PendingClose> {
        let counter = self.shared.counter(&item);
        counter.fetch_add(1, Ordering::SeqCst);
        match self.tx.send(Envelope::Close { engine, item }) {
            Ok(()) => Ok(()),
            Err(mpsc::error::SendError(env)) => {
                counter.fetch_sub(1, Ordering::SeqCst);
                match env {
                    Envelope::Close { item, .. } => Err(item),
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
    /// the ledger answers.
    pub(crate) async fn close_inline(&self, engine: &dyn Engine, item: PendingClose) {
        retry_close(engine, item, self.backoff).await;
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
            let (engine, item) = match env {
                Envelope::Close { engine, item } => (engine, item),
                #[cfg(feature = "fakes")]
                Envelope::Kill => return,
            };
            active.0.fetch_add(1, Ordering::SeqCst);
            let (active, shared) = (active.clone(), shared.clone());
            tokio::spawn(async move {
                let counter = shared.counter(&item);
                retry_close(&*engine, item, backoff).await;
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
async fn retry_close(engine: &dyn Engine, item: PendingClose, backoff: Backoff) {
    let mut attempt: u32 = 0;
    match item {
        PendingClose::Settle { ticket, actual } => loop {
            match engine.settle(&ticket, actual).await {
                Ok(_) => return,
                Err(e @ (SettleError::Conflict { .. } | SettleError::UnknownReservation(_))) => {
                    tracing::error!(?e, "settle answered with a bug; dropped, never retried");
                    return;
                }
                Err(SettleError::Ledger(fault)) => {
                    if fault.is_bug() {
                        tracing::error!(
                            ?fault,
                            "settle answered with a bug fault; stopped, never retried, the sweep closes the row"
                        );
                        return;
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
                Ok(_) => return,
                Err(fault) => {
                    if fault.is_bug() {
                        tracing::error!(
                            ?fault,
                            "void answered with a bug fault; stopped, never retried, the sweep closes the row"
                        );
                        return;
                    }
                    tokio::time::sleep(backoff.delay(attempt)).await;
                    attempt = attempt.saturating_add(1);
                }
            }
        },
        PendingClose::Seal { meter } => loop {
            match engine.seal(meter).await {
                Ok(_) => return,
                Err(fault) => {
                    if fault.is_bug() {
                        tracing::error!(
                            ?fault,
                            "seal answered with a bug fault; stopped, never retried, the sweep seals the meter"
                        );
                        return;
                    }
                    tokio::time::sleep(backoff.delay(attempt)).await;
                    attempt = attempt.saturating_add(1);
                }
            }
        },
    }
}
