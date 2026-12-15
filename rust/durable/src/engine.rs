use crate::{
    context::Progress,
    handler::{Registered, Registration},
    store::{HEARTBEAT_SECONDS, POLL_MILLIS},
    Ctx, Error, Event, Failure, HistoryPage, Key, Outcome, Receipt, Status, Store,
};
#[cfg(feature = "pg")]
use crate::store::StoreInner;
#[cfg(feature = "pg")]
use async_trait::async_trait;
use futures_util::FutureExt;
#[cfg(feature = "pg")]
use serde_json::Value;
#[cfg(feature = "pg")]
use std::any::TypeId;
use std::{
    panic::AssertUnwindSafe,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
#[cfg(feature = "pg")]
use tokio::sync::RwLock;
use tokio::sync::watch;

#[cfg(feature = "pg")]
#[async_trait]
pub trait PgRootSource: Send + Sync + 'static {
    type Event: Event;
    /// Called inside the claim transaction. Returning `Some` stages a fresh root in that same
    /// transaction; commit happens only if the ordinary delivery is also leased successfully.
    /// Returning `Ok(None)` commits read-only transactions (no XID assigned) to avoid rollback
    /// storms, so implementations must not emit `NOTIFY` or other non-XID side effects before
    /// returning `Ok(None)`.
    ///
    /// Every lock taken here must rank before `durable.admission` in `ci/lock-order.toml`: Durable
    /// admits the returned root after this returns. Do not admit a root on `tx` or lock an
    /// existing execution row here.
    async fn take(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        deployment: &str,
    ) -> Result<Option<(Key, Self::Event)>, Error>;
}

#[cfg(feature = "pg")]
#[async_trait]
pub(crate) trait ErasedSource: Send + Sync + 'static {
    async fn take(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        deployment: &str,
    ) -> Result<Option<(Key, &'static str, Value)>, Error>;
}

#[cfg(feature = "pg")]
#[async_trait]
impl<T: PgRootSource> ErasedSource for T {
    async fn take(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        deployment: &str,
    ) -> Result<Option<(Key, &'static str, Value)>, Error> {
        match PgRootSource::take(self, tx, deployment).await? {
            None => Ok(None),
            Some((key, event)) => {
                let value = serde_json::to_value(event)?;
                Ok(Some((key, T::Event::NAME, value)))
            }
        }
    }
}

#[cfg(feature = "pg")]
pub(crate) type SourceGate = RwLock<Option<Box<dyn ErasedSource>>>;

pub struct Builder<D> {
    store: Store,
    deps: Arc<D>,
    build: Option<String>,
    concurrency: usize,
    handlers: Vec<Registered<D>>,
    invalid: Option<Error>,
}
pub fn durable<D>(store: Store, deps: D) -> Builder<D> {
    Builder {
        store,
        deps: Arc::new(deps),
        build: None,
        concurrency: 1,
        handlers: Vec::new(),
        invalid: None,
    }
}
impl<D: Send + Sync + 'static> Builder<D> {
    pub fn deployment(mut self, build: impl Into<String>) -> Self {
        self.build = Some(build.into());
        self
    }
    pub fn concurrency(mut self, count: usize) -> Self {
        self.concurrency = count;
        self
    }
    pub fn handle<E>(mut self, handler: impl Registration<E, D>) -> Self {
        handler.register(&mut self);
        self
    }
    pub(crate) fn add(&mut self, handler: Registered<D>) {
        if handler.route.event.trim().is_empty()
            || handler.route.handler.trim().is_empty()
            || handler.route.max_attempts == 0
        {
            self.invalid = Some(Error::Registration(
                "event and handler names and attempt limits must be nonempty".into(),
            ));
        }
        for previous in &self.handlers {
            if previous.route.event == handler.route.event
                && (previous.event_type != handler.event_type
                    || (previous.route.handler == handler.route.handler
                        && previous.route.completion == handler.route.completion))
            {
                self.invalid = Some(Error::Registration(format!(
                    "duplicate event identity or handler for {}",
                    handler.route.event
                )));
            }
        }
        self.handlers.push(handler);
    }
    /// Starts the engine with a PostgreSQL source gate. Requires exactly one ordinary handler for
    /// the source event. The source's changes, the creation of the root and the lease of its first
    /// delivery commit together; the handler runs after that commit.
    #[cfg(feature = "pg")]
    pub async fn start_from_pg<S: PgRootSource>(self, source: S) -> Result<Engine<D>, Error> {
        if !matches!(self.store.inner, StoreInner::Postgres(_)) {
            return Err(Error::PostgreSqlRequired);
        }
        let event_name = S::Event::NAME;
        let event_type = TypeId::of::<S::Event>();
        let ordinary_count = self
            .handlers
            .iter()
            .filter(|h| {
                !h.route.completion && h.route.event == event_name && h.event_type == event_type
            })
            .count();
        if ordinary_count != 1 {
            return Err(Error::Registration(format!(
                "start_from_pg requires exactly one ordinary handler for {event_name}, found {ordinary_count}",
            )));
        }
        let gate = RwLock::new(Some(Box::new(source) as Box<dyn ErasedSource>));
        self.start_core(Some(gate)).await
    }
    pub async fn start(self) -> Result<Engine<D>, Error> {
        #[cfg(feature = "pg")]
        {
            self.start_core(None).await
        }
        #[cfg(not(feature = "pg"))]
        {
            self.start_core().await
        }
    }
    async fn start_core(
        self,
        #[cfg(feature = "pg")] source_gate: Option<SourceGate>,
    ) -> Result<Engine<D>, Error> {
        if let Some(error) = self.invalid {
            return Err(error);
        }
        let build = self.build.ok_or_else(|| {
            Error::Setting("deployment must identify the immutable executable".into())
        })?;
        if build.trim().is_empty() || self.concurrency == 0 {
            return Err(Error::Setting(
                "deployment must be nonempty and concurrency positive".into(),
            ));
        }
        let mut routes: Vec<_> = self
            .handlers
            .iter()
            .map(|handler| handler.route.clone())
            .collect();
        routes.sort();
        self.store.backend().register(&build, &routes).await?;
        let types = Arc::new(crate::event::EventTypes::default());
        for handler in &self.handlers {
            types.insert(&handler.route.event, handler.event_type)?;
        }
        let (draining, draining_rx) = watch::channel(false);
        let (alive, _) = watch::channel(self.concurrency);
        let inner = Arc::new(Runtime {
            types,
            store: self.store,
            deps: self.deps,
            build,
            handlers: self.handlers,
            #[cfg(feature = "pg")]
            source_gate,
            draining,
            alive,
        });
        let (stop, receiver) = watch::channel(false);
        let life = Arc::new(Life(stop));
        for _ in 0..self.concurrency {
            let guard = WorkerGuard(inner.alive.clone());
            tokio::spawn(worker(inner.clone(), receiver.clone(), draining_rx.clone(), guard));
        }
        Ok(Engine { inner, life })
    }
}
pub(crate) struct Runtime<D> {
    pub types: Arc<crate::event::EventTypes>,
    pub store: Store,
    pub build: String,
    deps: Arc<D>,
    handlers: Vec<Registered<D>>,
    #[cfg(feature = "pg")]
    source_gate: Option<SourceGate>,
    draining: watch::Sender<bool>,
    alive: watch::Sender<usize>,
}
struct WorkerGuard(watch::Sender<usize>);
impl Drop for WorkerGuard {
    fn drop(&mut self) {
        self.0.send_modify(|count| *count = count.saturating_sub(1));
    }
}
struct Life(watch::Sender<bool>);
impl Drop for Life {
    fn drop(&mut self) {
        self.0.send_replace(true);
    }
}
pub struct Engine<D> {
    pub(crate) inner: Arc<Runtime<D>>,
    life: Arc<Life>,
}
impl<D> Clone for Engine<D> {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            life: self.life.clone(),
        }
    }
}
impl<D> Engine<D> {
    pub async fn emit<E: Event>(&self, event: E) -> Result<Receipt, Error> {
        self.emit_with_key(event, Key::new()).await
    }
    pub async fn emit_with_key<E: Event>(&self, event: E, key: Key) -> Result<Receipt, Error> {
        self.inner.types.check::<E>()?;
        self.inner
            .store
            .backend()
            .admit(
                &self.inner.build,
                key,
                E::NAME,
                serde_json::to_value(event)?,
            )
            .await
    }
    pub async fn status(&self, key: Key) -> Result<Status, Error> {
        self.inner.store.backend().status(key).await
    }
    pub async fn after(&self, key: Key) -> Result<Outcome, Error> {
        loop {
            match self.status(key).await? {
                Status::Settled(outcome) => return Ok(outcome),
                Status::Running => tokio::time::sleep(Duration::from_millis(POLL_MILLIS)).await,
            }
        }
    }
    pub async fn history(&self, key: Key, after: u64, limit: u32) -> Result<HistoryPage, Error> {
        self.inner.store.backend().history(key, after, limit).await
    }
    /// Stops fresh-root acquisition on this engine and all its clones.
    /// Waits until every in-flight source transaction has committed or rolled back before returning,
    /// because the gate's read lock is held through each fresh-root transaction's commit or rollback,
    /// and acquiring the write lock here waits for all of those to drain.
    #[cfg(feature = "pg")]
    pub async fn stop_source(&self) {
        if let Some(gate) = &self.inner.source_gate {
            gate.write().await.take();
        }
    }
    /// Stops claiming new deliveries on this engine and waits up to `timeout` for locally running
    /// callbacks (and any claim already in progress) to finish, renew their leases, and commit
    /// their results. Does not touch any shared admission gate. Returns the number of worker tasks
    /// still running when `timeout` elapsed (`0` means every local worker exited before `timeout`;
    /// individual lease-loss or `finish()` errors are logged by the worker as usual).
    pub async fn stop_and_wait(&self, timeout: Duration) -> usize {
        self.inner.draining.send_replace(true);
        let mut alive = self.inner.alive.subscribe();
        let drained = matches!(
            tokio::time::timeout(timeout, alive.wait_for(|&count| count == 0)).await,
            Ok(Ok(_))
        );
        if drained { 0 } else { *alive.borrow() }
    }
}
async fn worker<D: Send + Sync + 'static>(
    runtime: Arc<Runtime<D>>,
    mut stop: watch::Receiver<bool>,
    mut draining: watch::Receiver<bool>,
    _guard: WorkerGuard,
) {
    loop {
        if *stop.borrow() || *draining.borrow() {
            return;
        }
        let claiming = async {
            #[cfg(feature = "pg")]
            if let (StoreInner::Postgres(pg), Some(gate)) =
                (&runtime.store.inner, &runtime.source_gate)
            {
                return pg.claim_from(&runtime.build, gate).await;
            }
            runtime.store.backend().claim(&runtime.build).await
        };
        // A hard-stopped worker drops an in-flight claim (a claim dropped before commit rolls back;
        // one already committed recovers on lease lapse). A graceful drain does NOT cancel an
        // in-progress claim: if PostgreSQL already committed the attempt increment (including for a
        // `max_attempts = 1` handler), letting this claim finish ensures the acquired delivery runs
        // to completion before the worker exits on the next loop check.
        let claimed = tokio::select! {
            biased;
            _ = stop.wait_for(|&stopped| stopped) => return,
            result = claiming => result,
        };
        let claim = match claimed {
            Ok(Some(claim)) => claim,
            result => {
                if let Err(error) = result {
                    tracing::error!(%error, "could not claim durable delivery");
                }
                tokio::select! {
                    biased;
                    _ = stop.wait_for(|&stopped| stopped) => return,
                    _ = draining.wait_for(|&is_draining| is_draining) => return,
                    _ = tokio::time::sleep(Duration::from_millis(POLL_MILLIS)) => {}
                }
                continue;
            }
        };
        let progress = Arc::new(Progress::default());
        let handler = runtime.handlers.iter().find(|handler| {
            handler.route.handler == claim.handler
                && handler.route.event == claim.event
                && handler.route.completion == claim.completion
        });
        let result = if let Some(handler) = handler {
            let context = Ctx {
                deps: runtime.deps.clone(),
                store: runtime.store.clone(),
                claim: claim.clone(),
                progress: progress.clone(),
                types: runtime.types.clone(),
            };
            let callback = AssertUnwindSafe((handler.invoke)(
                claim.payload.clone(),
                claim.prerequisite,
                context,
            ))
            .catch_unwind();
            tokio::pin!(callback);
            let renewals = async {
                loop {
                    tokio::time::sleep(Duration::from_secs(HEARTBEAT_SECONDS)).await;
                    if let Err(error) = runtime.store.backend().renew(&claim).await {
                        return error;
                    }
                }
            };
            tokio::pin!(renewals);
            let result = tokio::select! {
                biased;
                _ = stop.wait_for(|&stopped| stopped) => return,
                result = &mut callback => Some(match result {
                    Ok(result) => result,
                    Err(reason) => {
                        let message = reason.downcast_ref::<String>().map(String::as_str).or_else(|| reason.downcast_ref::<&str>().copied()).unwrap_or("non-string panic payload");
                        Err(Failure::retryable(format!("handler panicked: {message}")))
                    }
                }),
                error = &mut renewals => {
                    tracing::error!(error = ?error, delivery = %claim.delivery, "delivery no longer owned; dropping callback");
                    None
                }
            };
            match result {
                Some(result) => result,
                None => continue,
            }
        } else {
            Err(Failure::permanent(
                "saved handler is absent from its registered deployment",
            ))
        };
        let result = match progress.failure() {
            Some(failure) => Err(failure),
            None => result,
        };
        if let Err(error) = runtime
            .store
            .backend()
            .finish(&claim, result, progress.position.load(Ordering::Relaxed))
            .await
        {
            tracing::error!(%error, delivery = %claim.delivery, "could not finish durable delivery");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;
    use std::time::Duration;

    use clock::Clock;
    use serde::{Deserialize, Serialize};
    use tokio::sync::Notify;

    use crate::{durable, memory_store, Ctx, Event, Failure, Outcome, Status};

    #[derive(Clone, Serialize, Deserialize)]
    struct Work {
        label: String,
    }
    impl Event for Work {
        const NAME: &'static str = "graceful_stop_work";
    }

    struct Gate {
        started: Notify,
        release: Notify,
        ran: AtomicUsize,
    }

    #[crate::handler(max_attempts = 1)]
    async fn work_handler(event: Arc<Work>, ctx: Ctx<Arc<Gate>>) -> Result<(), Failure> {
        ctx.deps.ran.fetch_add(1, Ordering::SeqCst);
        if event.label == "first" {
            ctx.deps.started.notify_one();
            ctx.deps.release.notified().await;
        }
        Ok(())
    }

    #[crate::handler(max_attempts = 1)]
    async fn stuck_handler(_event: Arc<Work>, ctx: Ctx<Arc<Gate>>) -> Result<(), Failure> {
        ctx.deps.started.notify_one();
        std::future::pending::<Result<(), Failure>>().await
    }

    #[tokio::test]
    async fn stop_and_wait_finishes_in_flight_without_claiming_more(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let gate = Arc::new(Gate {
            started: Notify::new(),
            release: Notify::new(),
            ran: AtomicUsize::new(0),
        });
        let store = memory_store(Clock::real());
        let engine = durable(store, gate.clone())
            .deployment("v-test")
            .concurrency(1)
            .handle(work_handler)
            .start()
            .await?;

        let first = engine.emit(Work { label: "first".to_owned() }).await?;
        gate.started.notified().await;

        // Queue a second delivery while the single worker is busy on `first`.
        let second = engine.emit(Work { label: "second".to_owned() }).await?;

        let drain = tokio::spawn({
            let engine = engine.clone();
            async move { engine.stop_and_wait(Duration::from_secs(2)).await }
        });

        // Give `stop_and_wait` a moment to flip `draining = true`, then release `first`.
        tokio::time::sleep(Duration::from_millis(25)).await;
        gate.release.notify_one();

        let still_running = drain.await?;
        assert_eq!(still_running, 0, "in-flight worker should exit cleanly");
        assert_eq!(engine.status(first.key).await?, Status::Settled(Outcome::Succeeded));
        assert_eq!(
            engine.status(second.key).await?,
            Status::Running,
            "draining engine must not claim newly queued deliveries"
        );
        assert_eq!(gate.ran.load(Ordering::SeqCst), 1);
        Ok(())
    }

    #[tokio::test]
    async fn stop_and_wait_reports_stuck_workers_on_timeout(
    ) -> Result<(), Box<dyn std::error::Error>> {
        let gate = Arc::new(Gate {
            started: Notify::new(),
            release: Notify::new(),
            ran: AtomicUsize::new(0),
        });
        let engine = durable(memory_store(Clock::real()), gate.clone())
            .deployment("v-test-stuck")
            .concurrency(1)
            .handle(stuck_handler)
            .start()
            .await?;

        let _ = engine.emit(Work { label: "stuck".to_owned() }).await?;
        gate.started.notified().await;

        let still_running = engine.stop_and_wait(Duration::from_millis(50)).await;
        assert_eq!(still_running, 1);
        Ok(())
    }
}
