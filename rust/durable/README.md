# durable

Crash-recoverable, journaled event execution and event-tree settlement for Rust across PostgreSQL, SQLite, and in-memory stores.

## The problem

Multi-step background workflows (sending notifications, charging APIs, fanning out child jobs, and running cleanup/finalizers once an entire tree finishes) fail in subtle ways when built on plain job queues:

- **Duplicate execution on crash:** A worker runs step 1, crashes before step 2, and reruns step 1 from scratch on restart.
- **Orphaned fan-outs & premature finalization:** A parent job finishes or fails before its spawned child jobs settle, or cleanup runs while a grandchild is still executing.
- **Split-brain writes after lease expiry:** A stalled worker wakes up after another worker took over its lease and commits stale database mutations.
- **Deployment route drift:** Rolling out a new binary with changed handlers picks up half-finished deliveries from an older deployment and corrupts replay.

`durable` solves these with a minimal event-driven model:

- **Per-delivery ordered result journal (`ctx.run` & `ctx.emit`):** `Ctx<D>` is `!Clone` and takes `&mut self`, enforcing a single linear sequence of journal positions (`0, 1, 2, ...`). On retry after a crash, completed `ctx.run` slots return their saved JSON result without re-running the closure, and completed `ctx.emit` slots return the original `Receipt` without spawning duplicate child events. Skipping or diverging from prior slots fails fast with `Error::ReplayMismatch`.
- **Event-tree settlement & finalizers (`Settled<E>`):** Ordinary handlers take `(Arc<E>, Ctx<D>)`; completion handlers take `(Settled<E>, Ctx<D>)` and transition `waiting → ready` only after **every** ordinary handler of `E` *and* every emitted descendant event tree (including descendants' finalizers) has finished.
- **Lease fencing & database transaction authority (`ctx.execution()`):** Workers maintain a 30s lease renewed every 5s. Dependencies can call `execution.check_current_in(&mut tx)` (Postgres `FOR KEY SHARE`, which blocks takeover without blocking heartbeats) or `check_current_in_sqlite(&tx)` inside their own SQL transactions so a displaced worker can never commit domain writes.
- **Failure poisoning & panic containment:** If any `ctx.run` or `ctx.emit` fails, `Ctx` poisons the delivery so catching and ignoring the error cannot mask the failure. Panics convert cleanly into `Failure::retryable`.
- **Idempotent root admission & deployment isolation:** `emit_with_key` deduplicates identical `(key, event_name, payload)` and rejects mismatches with `Error::Conflict`. Every delivery is bound to its `deployment` string, and starting an engine with altered routes under the same `deployment` fails with `Error::Registration`.
- **Three pluggable backends:** PostgreSQL (`pg`, default), SQLite (`sqlite`, WAL + automatic migration), and `memory_store` (zero-DB deterministic tests powered by [`clock`](../clock/README.md)).

## How to use it

### Installation & features

```toml
[dependencies]
# Default: PostgreSQL backend (sqlx)
durable = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>" }

# SQLite-only (no sqlx/Postgres):
durable = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>", default-features = false, features = ["sqlite"] }

# Memory-only (e.g. unit-test-only crate):
durable = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>", default-features = false }
```

### Core concepts

1. **Define events** by implementing `durable::Event` (`Serialize + DeserializeOwned + Send + Sync + 'static` + unique `const NAME: &'static str`).
2. **Write handlers** using `#[durable::handler]` (from [`durable-derive`](./derive/README.md)):
   - Ordinary handler: `async fn step(event: Arc<MyEvent>, mut ctx: Ctx<Deps>) -> Result<(), Failure>`
   - Completion handler: `async fn on_done(event: Settled<MyEvent>, mut ctx: Ctx<Deps>) -> Result<(), Failure>`
   - Configure retries with `#[durable::handler(max_attempts = 3)]` (default `1`) and optional explicit `name = "..."`.
3. **Build & start an `Engine<D>`:**
   - Call `durable(store, deps).deployment("build-sha").concurrency(4).handle(h1).handle(h2).start().await?` (or `.start_from_pg(source).await?` to drain a Postgres queue table).
   - For PostgreSQL, run `durable::migrate(&pool).await?` explicitly during startup (SQLite runs `migrate_sqlite` automatically inside `sqlite_store`).
4. **Emit, observe, and drain:**
   - `engine.emit(ev)`, `engine.emit_with_key(ev, key)`, or (Postgres) `engine.emit_with_key_in(&mut tx, ev, key)`.
   - `engine.status(key)`, `engine.after(key)` (waits until settled), `engine.history(key, after, limit)`.
   - `engine.stop_source().await` (Postgres) + `engine.stop_and_wait(timeout).await` for graceful shutdown.

## Examples

### 1. Journaled steps, idempotent external calls, child events, and `Settled<E>` finalizer

Journal a stable idempotency key in a prior `ctx.run` before invoking an external side effect so a crash between the effect and journal commit cannot send it twice:

```rust
use std::sync::Arc;
use durable::{durable, memory_store, Ctx, Event, Failure, Key, Outcome, Settled};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
struct OrderPlaced {
    order_id: u64,
}
impl Event for OrderPlaced {
    const NAME: &'static str = "orders.placed.v1";
}

#[derive(Clone, Serialize, Deserialize)]
struct ReceiptEmailed {
    order_id: u64,
    message_id: Uuid,
}
impl Event for ReceiptEmailed {
    const NAME: &'static str = "orders.receipt_emailed.v1";
}

struct Deps;

#[durable::handler(max_attempts = 3)]
async fn fulfill_order(event: Arc<OrderPlaced>, mut ctx: Ctx<Deps>) -> Result<(), Failure> {
    // Step 0: journal a deterministic idempotency key once:
    let message_id = ctx.run(|| async { Ok(Uuid::new_v4()) }).await?;

    // Step 1: call external service with `message_id` (replayed as cached result on retry):
    ctx.run(|| async move {
        let _ = message_id; // send email with Idempotency-Key = message_id
        Ok(())
    })
    .await?;

    // Step 2: emit child event (replayed without duplicating on retry):
    ctx.emit(ReceiptEmailed { order_id: event.order_id, message_id }).await?;
    Ok(())
}

#[durable::handler]
async fn log_receipt(event: Arc<ReceiptEmailed>, _ctx: Ctx<Deps>) -> Result<(), Failure> {
    let _ = (event.order_id, event.message_id);
    Ok(())
}

#[durable::handler]
async fn on_order_settled(settled: Settled<OrderPlaced>, _ctx: Ctx<Deps>) -> Result<(), Failure> {
    // Runs ONLY after fulfill_order AND log_receipt (and any descendants) finish:
    assert_eq!(settled.outcome, Outcome::Succeeded);
    Ok(())
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let store = memory_store(clock::Clock::real());
    let engine = durable(store, Deps)
        .deployment("v1")
        .concurrency(2)
        .handle(fulfill_order)
        .handle(log_receipt)
        .handle(on_order_settled)
        .start()
        .await?;

    let key = Key::new();
    engine.emit_with_key(OrderPlaced { order_id: 42 }, key).await?;
    assert_eq!(engine.after(key).await?, Outcome::Succeeded);
    assert_eq!(engine.stop_and_wait(std::time::Duration::from_secs(2)).await, 0);
    Ok(())
}
```

### 2. Transactional admission & ownership fencing on PostgreSQL (`pg` feature)

Admit a root event atomically alongside your domain row, and fence handler SQL writes against lease takeover without blocking background heartbeats:

```rust,no_run
use std::sync::Arc;
use durable::{durable, migrate, pg_store, Ctx, Event, Failure, Key};
use serde::{Deserialize, Serialize};
use sqlx::PgPool;

#[derive(Clone, Serialize, Deserialize)]
struct ChargeRequested {
    invoice_id: i64,
}
impl Event for ChargeRequested {
    const NAME: &'static str = "billing.charge.v1";
}

struct AppDeps {
    pool: PgPool,
}

#[durable::handler(max_attempts = 3)]
async fn apply_charge(event: Arc<ChargeRequested>, mut ctx: Ctx<AppDeps>) -> Result<(), Failure> {
    let pool = ctx.deps.pool.clone();
    let authority = ctx.execution();

    ctx.run(|| async move {
        let mut tx = pool.begin().await.map_err(Failure::retryable)?;
        // Fails with Error::LostOwnership if another worker took over this delivery:
        authority.check_current_in(&mut tx).await.map_err(Failure::permanent)?;

        sqlx::query("UPDATE invoices SET status = 'charged' WHERE id = $1")
            .bind(event.invoice_id)
            .execute(&mut *tx)
            .await
            .map_err(Failure::retryable)?;

        tx.commit().await.map_err(Failure::retryable)?;
        Ok(())
    })
    .await
}

async fn enqueue_in_tx(pool: PgPool, invoice_id: i64) -> Result<(), Box<dyn std::error::Error>> {
    migrate(&pool).await?;
    let engine = durable(pg_store(pool.clone()), AppDeps { pool: pool.clone() })
        .deployment("build-abc123")
        .concurrency(4)
        .handle(apply_charge)
        .start()
        .await?;

    let mut tx = pool.begin().await?;
    // ... insert domain row on `tx` ...
    engine.emit_with_key_in(&mut tx, ChargeRequested { invoice_id }, Key::new()).await?;
    tx.commit().await?;
    Ok(())
}
```

### 3. Pulling roots from a PostgreSQL queue table via `PgRootSource`

Use `start_from_pg` when an upstream table owns pending work and you want workers to claim and create the durable root in a single atomic transaction:

```rust,no_run
use std::sync::Arc;
use durable::{durable, pg_store, Ctx, Error, Event, Failure, Key, PgRootSource};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

#[derive(Clone, Serialize, Deserialize)]
struct JobArrived;
impl Event for JobArrived {
    const NAME: &'static str = "queue.arrived.v1";
}

struct PendingTableSource;

#[async_trait::async_trait]
impl PgRootSource for PendingTableSource {
    type Event = JobArrived;

    async fn take(
        &self,
        tx: &mut Transaction<'_, Postgres>,
        _deployment: &str,
    ) -> Result<Option<(Key, JobArrived)>, Error> {
        let id: Option<Uuid> = sqlx::query_scalar(
            "DELETE FROM app.pending
             WHERE key = (SELECT key FROM app.pending FOR UPDATE SKIP LOCKED LIMIT 1)
             RETURNING key",
        )
        .fetch_optional(&mut **tx)
        .await?;

        Ok(id.map(|u| (Key::from_uuid(u), JobArrived)))
    }
}

#[durable::handler]
async fn handle_arrived(_ev: Arc<JobArrived>, _ctx: Ctx<()>) -> Result<(), Failure> {
    Ok(())
}

async fn run_sourced_worker(pool: PgPool) -> Result<(), Error> {
    let engine = durable(pg_store(pool), ())
        .deployment("build-abc123")
        .concurrency(2)
        .handle::<JobArrived>(handle_arrived)
        .start_from_pg(PendingTableSource)
        .await?;

    // During graceful shutdown, stop pulling new roots while letting active trees finish:
    engine.stop_source().await;
    let _remaining = engine.stop_and_wait(std::time::Duration::from_secs(10)).await;
    Ok(())
}
```

### 4. Local-first persistence with SQLite (`sqlite` feature)

`sqlite_store` enables WAL mode, foreign keys, and `busy_timeout = 5000`, and migrates its `durable_*` tables automatically:

```rust,no_run
use durable::{durable, sqlite_store, Ctx, Event, Failure, Key, Outcome};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Serialize, Deserialize)]
struct SyncTick {
    seq: u64,
}
impl Event for SyncTick {
    const NAME: &'static str = "local.sync_tick.v1";
}

#[durable::handler]
async fn run_sync(_ev: Arc<SyncTick>, _ctx: Ctx<()>) -> Result<(), Failure> {
    Ok(())
}

async fn run_local(db_path: &std::path::Path) -> Result<(), Box<dyn std::error::Error>> {
    let store = sqlite_store(db_path, clock::Clock::real())?;
    let engine = durable(store, ())
        .deployment("desktop-v1")
        .concurrency(1)
        .handle(run_sync)
        .start()
        .await?;

    let key = Key::new();
    engine.emit_with_key(SyncTick { seq: 1 }, key).await?;
    assert_eq!(engine.after(key).await?, Outcome::Succeeded);
    Ok(())
}
```

### 5. Paginated attempt history inspection

```rust,no_run
use durable::{Engine, Key};

async fn dump_history<D: Send + Sync + 'static>(engine: &Engine<D>, key: Key) -> Result<(), durable::Error> {
    let mut cursor = 0;
    loop {
        let page = engine.history(key, cursor, 50).await?;
        for attempt in page.attempts {
            println!("#{} {} attempt {} -> {:?}", attempt.sequence, attempt.handler, attempt.number, attempt.outcome);
        }
        match page.next {
            Some(next) => cursor = next,
            None => break,
        }
    }
    Ok(())
}
```

## What it does not do

- **External side-effect idempotency belongs to callers/dependencies:** `ctx.run` journals the return value *after* the closure completes. If a process dies after an external API call succeeds but before the journal commits, the closure runs again on retry—journal a stable idempotency key in a prior `ctx.run` or recover from the external system.
- **No automatic PostgreSQL migration on `start()`:** Call `durable::migrate(&pool).await?` explicitly at boot.
- **No backoff delays between retries:** Retryable failures immediately re-enter `ready` (polled every `100ms`).
- **No `PgRootSource` or `emit_with_key_in` on SQLite/memory stores:** Those transactional hooks are PostgreSQL-specific.
- **`HistoryPage` is a snapshot, not a stream:** `AttemptOutcome::Running` rows update in place as attempts complete or are interrupted.

## Companion crates

- [`durable-derive`](./derive/README.md) — `#[durable::handler]` procedural macro.
- [`clock`](../clock/README.md) — deterministic wall-clock & stopwatch injection for `memory_store` and `sqlite_store`.
