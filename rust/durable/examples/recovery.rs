//! Run `recovery memory`, `recovery postgres <URL>`, or `recovery source <URL>` against a disposable database.
//! The PostgreSQL demonstration kills two worker processes at separate commit boundaries.
//! The source demonstration tests two shutdown paths: stop_source blocks until the in-flight claim
//! commits, and dropping the last Engine mid-acquisition leaves later work untouched.
#[path = "recovery/source.rs"]
mod source;
use durable::{
    durable, memory_store, migrate, pg_store, Ctx, Engine, Event, Failure, Key, Outcome, Settled,
    Store,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{PgPool, Row};
use std::{
    collections::HashMap,
    error::Error,
    process::{Child, Command},
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::Duration,
};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
#[derive(Clone, Serialize, Deserialize)]
struct Requested {
    operation: Uuid,
}
impl Event for Requested {
    const NAME: &'static str = "example.requested";
}
#[derive(Clone, Serialize, Deserialize)]
struct Recorded {
    operation: Uuid,
    result: Uuid,
}
impl Event for Recorded {
    const NAME: &'static str = "example.recorded";
}
#[derive(Serialize, Deserialize)]
struct Finished {
    operation: Uuid,
}
impl Event for Finished {
    const NAME: &'static str = "example.finished";
}
#[derive(Serialize, Deserialize)]
struct Broken;
impl Event for Broken {
    const NAME: &'static str = "example.broken";
}
#[derive(Serialize, Deserialize)]
struct WrongBroken;
impl Event for WrongBroken {
    const NAME: &'static str = Broken::NAME;
}
#[derive(Serialize, Deserialize)]
struct Collision;
impl Event for Collision {
    const NAME: &'static str = "example.collision";
}
#[derive(Serialize, Deserialize)]
struct Held(Key);
impl Event for Held {
    const NAME: &'static str = "example.held";
}

#[derive(Default)]
struct Local {
    values: Mutex<HashMap<Uuid, Uuid>>,
    purchases: AtomicUsize,
    callbacks: AtomicUsize,
    finishes: AtomicUsize,
    authorities: Mutex<Vec<durable::Execution>>,
}
#[derive(Clone)]
struct Deps {
    local: Arc<Local>,
    pool: Option<PgPool>,
    crash: bool,
}
impl Deps {
    async fn save(&self, operation: Uuid) -> std::result::Result<Uuid, Failure> {
        if let Some(pool) = &self.pool {
            // The dependency owns repeat safety, including the original returned value.
            sqlx::query_scalar("INSERT INTO durable_demo.operation(id,result) VALUES($1,$2) ON CONFLICT(id) DO UPDATE SET calls=durable_demo.operation.calls+1 RETURNING result")
                .bind(operation).bind(Uuid::new_v4()).fetch_one(pool).await.map_err(Failure::retryable)
        } else {
            self.local.purchases.fetch_add(1, Ordering::SeqCst);
            let mut values = self.local.values.lock().map_err(Failure::permanent)?;
            Ok(*values.entry(operation).or_insert_with(Uuid::new_v4))
        }
    }
    async fn crash_at(&self, operation: Uuid, phase: i32) -> std::result::Result<(), Failure> {
        if self.crash {
            if let Some(pool) = &self.pool {
                let changed = sqlx::query(
                    "UPDATE durable_demo.operation SET phase=phase+1 WHERE id=$1 AND phase=$2",
                )
                .bind(operation)
                .bind(phase)
                .execute(pool)
                .await
                .map_err(Failure::retryable)?;
                if changed.rows_affected() == 1 {
                    println!("worker {} exits after phase {phase}", std::process::id());
                    std::process::exit(77 + phase);
                }
            }
        }
        Ok(())
    }
}
#[durable::handler(max_attempts = 3)]
async fn record(event: Arc<Requested>, mut ctx: Ctx<Deps>) -> std::result::Result<(), Failure> {
    let deps = ctx.deps.clone();
    let result = ctx
        .run(|| async {
            let result = deps.save(event.operation).await?;
            deps.crash_at(event.operation, 0).await?;
            Ok(result)
        })
        .await?;
    ctx.emit(Recorded {
        operation: event.operation,
        result,
    })
    .await?;
    ctx.emit(Recorded {
        operation: event.operation,
        result,
    })
    .await?;
    deps.crash_at(event.operation, 1).await?;
    if deps.pool.is_none() && deps.local.callbacks.fetch_add(1, Ordering::SeqCst) == 0 {
        return Err(Failure::retryable(
            "demonstrate replay after accepted children",
        ));
    }
    Ok(())
}
#[durable::handler]
async fn finish_child(
    event: Settled<Recorded>,
    mut ctx: Ctx<Deps>,
) -> std::result::Result<(), Failure> {
    assert_eq!(event.outcome, Outcome::Succeeded);
    ctx.emit(Finished {
        operation: event.event.operation,
    })
    .await?;
    Ok(())
}
#[durable::handler(max_attempts = 3)]
async fn save_finish(event: Arc<Finished>, mut ctx: Ctx<Deps>) -> std::result::Result<(), Failure> {
    let deps = ctx.deps.clone();
    // A stable effect key is itself a saved result before the dependency uses it.
    let id = ctx.run(|| async { Ok(Uuid::new_v4()) }).await?;
    ctx.run(|| async {
        if let Some(pool) = &deps.pool {
            sqlx::query("INSERT INTO durable_demo.finished(id,operation) VALUES($1,$2) ON CONFLICT(id) DO NOTHING")
                .bind(id).bind(event.operation).execute(pool).await.map_err(Failure::retryable)?;
        } else { deps.local.finishes.fetch_add(1, Ordering::SeqCst); }
        Ok(())
    }).await?;
    Ok(())
}
#[durable::handler]
async fn finish_root(
    event: Settled<Requested>,
    ctx: Ctx<Deps>,
) -> std::result::Result<(), Failure> {
    assert_eq!(event.outcome, Outcome::Succeeded);
    let count = if let Some(pool) = &ctx.deps.pool {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM durable_demo.finished WHERE operation=$1",
        )
        .bind(event.event.operation)
        .fetch_one(pool)
        .await
        .map_err(Failure::retryable)?
    } else {
        ctx.deps.local.finishes.load(Ordering::SeqCst) as i64
    };
    if count != 2 {
        return Err(Failure::permanent(format!(
            "completion ran before two descendant writes: {count}"
        )));
    }
    Ok(())
}
#[durable::handler(max_attempts = 2)]
async fn catch_failure(_: Arc<Broken>, mut ctx: Ctx<Deps>) -> std::result::Result<(), Failure> {
    let result = ctx
        .run::<(), _, _>(|| async { Err(Failure::retryable("deliberately caught")) })
        .await;
    assert!(result.is_err());
    assert!(ctx
        .emit(Finished {
            operation: Uuid::new_v4()
        })
        .await
        .is_err());
    Ok(())
}
#[durable::handler]
async fn collide(_: Arc<Collision>, mut ctx: Ctx<Deps>) -> std::result::Result<(), Failure> {
    assert!(ctx.emit(WrongBroken).await.is_err());
    Ok(())
}
#[durable::handler]
async fn hold_transaction(held: Arc<Held>, ctx: Ctx<Deps>) -> std::result::Result<(), Failure> {
    if let Some(pool) = &ctx.deps.pool {
        let authority = ctx.execution();
        let mut tx = pool.begin().await.map_err(Failure::retryable)?;
        authority
            .check_current_in(&mut tx)
            .await
            .map_err(Failure::permanent)?;
        let delivery = sqlx::query_scalar::<_, Uuid>(
            "SELECT delivery FROM durable.attempt WHERE root_key=$1 AND ended_at IS NULL",
        )
        .bind(held.0.as_uuid())
        .fetch_one(&mut *tx)
        .await
        .map_err(Failure::permanent)?;
        // A renewal can lock this row immediately. Replacing the worker must wait for the domain transaction.
        sqlx::query("SELECT id FROM durable.delivery WHERE id=$1 FOR NO KEY UPDATE NOWAIT")
            .bind(delivery)
            .fetch_one(pool)
            .await
            .map_err(Failure::permanent)?;
        let takeover =
            sqlx::query("SELECT id FROM durable.delivery WHERE id=$1 FOR UPDATE SKIP LOCKED")
                .bind(delivery)
                .fetch_optional(pool)
                .await
                .map_err(Failure::permanent)?;
        assert!(takeover.is_none());
        // Cross a scheduled heartbeat with the domain transaction still open.
        tokio::time::sleep(Duration::from_secs(6)).await;
        tx.commit().await.map_err(Failure::retryable)?;
        ctx.deps
            .local
            .authorities
            .lock()
            .map_err(Failure::permanent)?
            .push(authority);
    }
    Ok(())
}
fn deployment() -> Result<String> {
    Ok(format!(
        "{:x}",
        Sha256::digest(std::fs::read(std::env::current_exe()?)?)
    ))
}
async fn start(store: Store, deps: Deps, build: &str) -> Result<Engine<Deps>> {
    Ok(durable(store, deps)
        .deployment(build)
        .concurrency(1)
        .handle::<Requested>(record)
        .handle::<Settled<Recorded>>(finish_child)
        .handle::<Finished>(save_finish)
        .handle::<Settled<Requested>>(finish_root)
        .handle::<Broken>(catch_failure)
        .handle::<Held>(hold_transaction)
        .handle::<Collision>(collide)
        .start()
        .await?)
}
async fn additional_checks(engine: &Engine<Deps>, deps: &Deps) -> Result<()> {
    assert!(matches!(
        engine.emit(WrongBroken).await,
        Err(durable::Error::Registration(_))
    ));
    let collision = engine.emit(Collision).await?;
    assert_eq!(engine.after(collision.key).await?, Outcome::Failed);
    let broken = engine.emit(Broken).await?;
    assert_eq!(engine.after(broken.key).await?, Outcome::Failed);
    let history = engine.history(broken.key, 0, 10).await?;
    assert_eq!(history.attempts.len(), 2);
    assert!(history
        .attempts
        .iter()
        .all(|attempt| matches!(attempt.outcome, durable::AttemptOutcome::Failed(_))));
    let key = Key::new();
    let held = engine.emit_with_key(Held(key), key).await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(12), engine.after(held.key)).await??,
        Outcome::Succeeded
    );
    if let Some(pool) = &deps.pool {
        let authority = deps
            .local
            .authorities
            .lock()
            .map_err(|error| format!("authority lock: {error}"))?
            .pop()
            .ok_or("missing saved authority")?;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            authority.check_current_in(&mut tx).await,
            Err(durable::Error::LostOwnership)
        ));
        tx.rollback().await?;
        let mut tx = pool.begin().await?;
        assert!(matches!(
            engine
                .emit_with_key_in(&mut tx, WrongBroken, Key::new())
                .await,
            Err(durable::Error::Registration(_))
        ));
        tx.rollback().await?;
    }
    Ok(())
}
async fn memory() -> Result<()> {
    let local = Arc::new(Local::default());
    let deps = Deps {
        local: local.clone(),
        pool: None,
        crash: false,
    };
    let engine = start(
        memory_store(clock::Clock::real()),
        deps.clone(),
        &deployment()?,
    )
    .await?;
    let event = Requested {
        operation: Uuid::new_v4(),
    };
    let receipt = engine.emit(event.clone()).await?;
    assert_eq!(engine.after(receipt.key).await?, Outcome::Succeeded);
    assert_eq!(engine.emit_with_key(event, receipt.key).await?, receipt);
    assert!(matches!(
        engine
            .emit_with_key(
                Requested {
                    operation: Uuid::new_v4()
                },
                receipt.key
            )
            .await,
        Err(durable::Error::Conflict)
    ));
    assert_eq!(local.purchases.load(Ordering::SeqCst), 1);
    assert_eq!(local.finishes.load(Ordering::SeqCst), 2);
    additional_checks(&engine, &deps).await?;
    println!("memory passed: saved-result replay, two distinct children, descendants before completion, immutable root key, caught failures and retry limit");
    Ok(())
}
struct Workers(Vec<Child>);
impl Drop for Workers {
    fn drop(&mut self) {
        for child in &mut self.0 {
            if let Err(error) = child.kill() {
                eprintln!("worker stop: {error}");
            }
            if let Err(error) = child.wait() {
                eprintln!("worker wait: {error}");
            }
        }
    }
}
fn spawn(url: &str, key: Key) -> Result<Child> {
    Ok(Command::new(std::env::current_exe()?)
        .args(["worker", url, &key.to_string()])
        .spawn()?)
}
async fn postgres(url: &str) -> Result<()> {
    let pool = PgPool::connect(url).await?;
    migrate(&pool).await?;
    sqlx::Executor::execute(&pool, "CREATE SCHEMA IF NOT EXISTS durable_demo; CREATE TABLE IF NOT EXISTS durable_demo.operation(id uuid PRIMARY KEY,result uuid NOT NULL,calls integer NOT NULL DEFAULT 1,phase integer NOT NULL DEFAULT 0); CREATE TABLE IF NOT EXISTS durable_demo.finished(id uuid PRIMARY KEY,operation uuid NOT NULL)").await?;
    let deps = Deps {
        local: Arc::default(),
        pool: Some(pool.clone()),
        crash: false,
    };
    let build = deployment()?;
    let engine = start(pg_store(pool.clone()), deps.clone(), &build).await?;
    let key = Key::new();
    let operation = Uuid::new_v4();
    let event = Requested { operation };
    let rollback_key = Key::new();
    let mut rollback = pool.begin().await?;
    engine
        .emit_with_key_in(&mut rollback, Held(rollback_key), rollback_key)
        .await?;
    rollback.rollback().await?;
    assert!(matches!(
        engine.status(rollback_key).await,
        Err(durable::Error::UnknownKey)
    ));
    let mut tx = pool.begin().await?;
    engine.emit_with_key_in(&mut tx, event.clone(), key).await?;
    drop(engine);
    tx.commit().await?;
    let incompatible = start(
        pg_store(pool.clone()),
        deps.clone(),
        &format!("{build}:incompatible"),
    )
    .await?;
    let other = incompatible.emit(Broken).await?;
    assert_eq!(incompatible.after(other.key).await?, Outcome::Failed);
    assert_eq!(incompatible.status(key).await?, durable::Status::Running);
    let attempts: i64 =
        sqlx::query_scalar("SELECT count(*) FROM durable.attempt WHERE root_key=$1")
            .bind(key.as_uuid())
            .fetch_one(&pool)
            .await?;
    assert_eq!(attempts, 0);
    drop(incompatible);
    let mut workers = Workers(vec![spawn(url, key)?, spawn(url, key)?]);
    let timer = clock::Clock::real().stopwatch();
    let mut crashes = 0;
    loop {
        let settled: bool = sqlx::query_scalar("SELECT e.settled FROM durable.root r JOIN durable.event e ON e.id=r.event WHERE r.key=$1").bind(key.as_uuid()).fetch_one(&pool).await?;
        if settled {
            break;
        }
        if timer.elapsed() >= Duration::from_secs(110) {
            return Err("restart demonstration timed out".into());
        }
        for child in &mut workers.0 {
            if let Some(status) = child.try_wait()? {
                if status.code() != Some(77) && status.code() != Some(78) {
                    return Err(format!("worker exited unexpectedly: {status}").into());
                }
                crashes += 1;
                *child = spawn(url, key)?;
            }
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    drop(workers);
    assert_eq!(crashes, 2);
    let engine = start(pg_store(pool.clone()), deps.clone(), &build).await?;
    assert_eq!(engine.after(key).await?, Outcome::Succeeded);
    let receipt = engine.emit_with_key(event.clone(), key).await?;
    assert_eq!(engine.emit_with_key(event, key).await?, receipt);
    assert!(matches!(
        engine
            .emit_with_key(
                Requested {
                    operation: Uuid::new_v4()
                },
                key
            )
            .await,
        Err(durable::Error::Conflict)
    ));
    let row = sqlx::query("SELECT calls,phase FROM durable_demo.operation WHERE id=$1")
        .bind(operation)
        .fetch_one(&pool)
        .await?;
    assert_eq!(row.try_get::<i32, _>("calls")?, 2);
    assert_eq!(row.try_get::<i32, _>("phase")?, 2);
    let children: i64 =
        sqlx::query_scalar("SELECT count(*) FROM durable.event WHERE root_key=$1 AND name=$2")
            .bind(key.as_uuid())
            .bind(Recorded::NAME)
            .fetch_one(&pool)
            .await?;
    assert_eq!(children, 2);
    let history = engine.history(key, 0, 100).await?;
    assert_eq!(
        history
            .attempts
            .iter()
            .filter(|attempt| matches!(attempt.outcome, durable::AttemptOutcome::Interrupted))
            .count(),
        2
    );
    additional_checks(&engine, &deps).await?;
    println!("postgres passed: two worker deaths, two independent worker processes, original result recovery, exactly two children, full completion, caught failure retries, transaction heartbeat, stale authority refusal, deployment isolation, type identity and admission rollback");
    Ok(())
}
#[tokio::main]
async fn main() -> Result<()> {
    let args: Vec<_> = std::env::args().collect();
    match args.get(1).map(String::as_str) {
        Some("memory") => memory().await,
        Some("postgres") => postgres(args.get(2).ok_or("missing disposable PostgreSQL URL")?).await,
        Some("source") => {
            source::run(args.get(2).ok_or("missing disposable PostgreSQL URL")?).await
        }
        Some("worker") => {
            let url = args.get(2).ok_or("missing PostgreSQL URL")?;
            let key = Key::from_uuid(args.get(3).ok_or("missing root key")?.parse()?);
            let pool = PgPool::connect(url).await?;
            let engine = start(
                pg_store(pool.clone()),
                Deps {
                    local: Arc::default(),
                    pool: Some(pool),
                    crash: true,
                },
                &deployment()?,
            )
            .await?;
            assert_eq!(engine.after(key).await?, Outcome::Succeeded);
            Ok(())
        }
        _ => Err("usage: recovery memory | postgres <URL> | source <URL>".into()),
    }
}
