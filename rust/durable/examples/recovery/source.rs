use durable::{durable, migrate, pg_store, Ctx, Event, Failure, Key, Outcome, PgRootSource};
use futures_util::FutureExt;
use serde::{Deserialize, Serialize};
use sqlx::PgPool;
use std::{error::Error, sync::Arc, time::Duration};
use uuid::Uuid;

type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Clone, Serialize, Deserialize)]
struct Arrived;
impl Event for Arrived {
    const NAME: &'static str = "demo.arrived";
}

#[durable::handler(name = "demo.arrived")]
async fn handle_arrived(_event: Arc<Arrived>, _ctx: Ctx<()>) -> std::result::Result<(), Failure> {
    Ok(())
}

struct DemoSource;

#[async_trait::async_trait]
impl PgRootSource for DemoSource {
    type Event = Arrived;
    async fn take(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        _: &str,
    ) -> std::result::Result<Option<(Key, Arrived)>, durable::Error> {
        // Lets the shutdown check hold an acquisition before it has looked at the queue.
        sqlx::query("SELECT pg_advisory_xact_lock_shared(888002)")
            .execute(&mut **tx)
            .await?;
        let key: Option<Uuid> = sqlx::query_scalar(
            "DELETE FROM demo_source.pending \
             WHERE key=(SELECT key FROM demo_source.pending FOR UPDATE SKIP LOCKED LIMIT 1) \
             RETURNING key",
        )
        .fetch_optional(&mut **tx)
        .await
        .map_err(durable::Error::from)?;
        Ok(key.map(|id| (Key::from_uuid(id), Arrived)))
    }
}

/// Waits until a transaction is queued behind advisory lock `id`, and names that transaction.
async fn blocked_on(pool: &PgPool, id: i64) -> Result<String> {
    Ok(tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let waiting: Option<String> = sqlx::query_scalar(
                "SELECT virtualtransaction FROM pg_locks \
                 WHERE locktype='advisory' AND classid=0 AND objid=$1::oid AND objsubid=1 AND NOT granted",
            )
            .bind(id)
            .fetch_optional(pool)
            .await?;
            if let Some(transaction) = waiting {
                break Ok::<_, sqlx::Error>(transaction);
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??)
}

/// Dropping the last Engine while its worker is acquiring must leave later work for a live worker.
async fn dropped_engine_takes_nothing(pool: &PgPool, build: &str) -> Result<()> {
    let mut lock_conn = pool.acquire().await?;
    sqlx::query("SELECT pg_advisory_lock(888002)")
        .execute(&mut *lock_conn)
        .await?;
    let engine = durable(pg_store(pool.clone()), ())
        .deployment(build)
        .concurrency(1)
        .handle::<Arrived>(handle_arrived)
        .start_from_pg(DemoSource)
        .await?;
    let transaction = blocked_on(pool, 888002).await?;

    drop(engine);
    let key = Key::new();
    sqlx::query("INSERT INTO demo_source.pending(key) VALUES($1)")
        .bind(key.as_uuid())
        .execute(pool)
        .await?;
    sqlx::query("SELECT pg_advisory_unlock(888002)")
        .execute(&mut *lock_conn)
        .await?;

    // Only after the held transaction ends is it known what that transaction committed.
    tokio::time::timeout(Duration::from_secs(10), async {
        while sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS(SELECT 1 FROM pg_locks WHERE virtualtransaction=$1)",
        )
        .bind(&transaction)
        .fetch_one(pool)
        .await?
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        Ok::<(), sqlx::Error>(())
    })
    .await??;
    let left: (i64, i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM demo_source.pending WHERE key=$1), \
         (SELECT count(*) FROM durable.root WHERE key=$1), \
         (SELECT count(*) FROM durable.attempt WHERE root_key=$1)",
    )
    .bind(key.as_uuid())
    .fetch_one(pool)
    .await?;
    assert_eq!(
        left,
        (1, 0, 0),
        "dropped engine must leave (pending, roots, attempts) for later work untouched"
    );
    sqlx::query("DELETE FROM demo_source.pending WHERE key=$1")
        .bind(key.as_uuid())
        .execute(pool)
        .await?;
    Ok(())
}

pub(super) async fn run(url: &str) -> Result<()> {
    let pool = PgPool::connect(url).await?;
    migrate(&pool).await?;
    // The trigger fires BEFORE INSERT on durable.attempt, inside the same transaction
    // as source.take() — the callback returns before the attempt row is inserted, since
    // lease_delivery runs after admit_fresh within that transaction.
    // It acquires a shared xact advisory lock only for the first UUID, blocking while the
    // test holds an exclusive session lock on the same id.
    sqlx::Executor::execute(&pool,
        "CREATE SCHEMA IF NOT EXISTS demo_source; \
         CREATE TABLE IF NOT EXISTS demo_source.pending(key uuid PRIMARY KEY); \
         CREATE TABLE IF NOT EXISTS demo_source.pause_key(key uuid PRIMARY KEY); \
         CREATE OR REPLACE FUNCTION demo_source.pause_first() RETURNS trigger LANGUAGE plpgsql AS $$ \
         BEGIN IF EXISTS(SELECT 1 FROM demo_source.pause_key WHERE key=NEW.root_key) \
         THEN PERFORM pg_advisory_xact_lock_shared(888001); END IF; RETURN NEW; END; $$; \
         DROP TRIGGER IF EXISTS pause_first ON durable.attempt; \
         CREATE TRIGGER pause_first BEFORE INSERT ON durable.attempt \
         FOR EACH ROW EXECUTE FUNCTION demo_source.pause_first()",
    ).await?;

    let build = format!("{}-source", super::deployment()?);
    dropped_engine_takes_nothing(&pool, &build).await?;

    let first_key = Key::new();
    let second_key = Key::new();
    let third_key = Key::new();
    sqlx::query("INSERT INTO demo_source.pause_key(key) VALUES($1)")
        .bind(first_key.as_uuid())
        .execute(&pool)
        .await?;
    sqlx::query("INSERT INTO demo_source.pending(key) VALUES($1)")
        .bind(first_key.as_uuid())
        .execute(&pool)
        .await?;

    let mut lock_conn = pool.acquire().await?;
    sqlx::query("SELECT pg_advisory_lock(888001)")
        .execute(&mut *lock_conn)
        .await?;

    let engine = durable(pg_store(pool.clone()), ())
        .deployment(&build)
        .concurrency(1)
        .handle::<Arrived>(handle_arrived)
        .start_from_pg(DemoSource)
        .await?;

    // Wait until the trigger is blocked waiting for the shared lock.
    blocked_on(&pool, 888001).await?;

    // The gate read lock is held inside the blocked claim transaction.
    let engine_for_stop = engine.clone();
    let mut stop_fut = Box::pin(engine_for_stop.stop_source());
    assert!(
        stop_fut.as_mut().now_or_never().is_none(),
        "stop_source must be Pending while gate held"
    );

    sqlx::query("SELECT pg_advisory_unlock(888001)")
        .execute(&mut *lock_conn)
        .await?;
    drop(lock_conn);
    stop_fut.await;

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), engine.after(first_key)).await??,
        Outcome::Succeeded
    );

    // Insert second key; primary source is stopped so it won't consume it.
    sqlx::query("INSERT INTO demo_source.pending(key) VALUES($1)")
        .bind(second_key.as_uuid())
        .execute(&pool)
        .await?;

    // Ordinary work still runs on the stopped engine (workers live; only the source gate is gone).
    engine.emit_with_key(Arrived, third_key).await?;
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), engine.after(third_key)).await??,
        Outcome::Succeeded
    );

    let second_in_pending: i64 =
        sqlx::query_scalar("SELECT count(*) FROM demo_source.pending WHERE key=$1")
            .bind(second_key.as_uuid())
            .fetch_one(&pool)
            .await?;
    assert_eq!(
        second_in_pending, 1,
        "stopped primary must not consume second source key"
    );

    // Peer engine shares the same PgRootSource implementation and deployment.
    let peer = durable(pg_store(pool.clone()), ())
        .deployment(&build)
        .concurrency(1)
        .handle::<Arrived>(handle_arrived)
        .start_from_pg(DemoSource)
        .await?;

    // Queue removal and root creation commit together; poll durable.root to confirm
    // before calling peer.after to avoid UnknownKey.
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let exists: bool =
                sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM durable.root WHERE key=$1)")
                    .bind(second_key.as_uuid())
                    .fetch_one(&pool)
                    .await?;
            if exists {
                break Ok::<(), sqlx::Error>(());
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await??;

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(10), peer.after(second_key)).await??,
        Outcome::Succeeded
    );

    let run_keys: Vec<Uuid> = vec![
        first_key.as_uuid(),
        second_key.as_uuid(),
        third_key.as_uuid(),
    ];
    let roots: i64 =
        sqlx::query_scalar("SELECT count(DISTINCT key) FROM durable.root WHERE key = ANY($1)")
            .bind(&run_keys[..])
            .fetch_one(&pool)
            .await?;
    assert_eq!(roots, 3);
    let first_attempts: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM durable.attempt WHERE number=1 AND root_key = ANY($1)",
    )
    .bind(&run_keys[..])
    .fetch_one(&pool)
    .await?;
    assert_eq!(first_attempts, 3);

    println!("source passed: dropped engine left later work pending, stop_source blocked (Pending), released, first root succeeded, ordinary work on stopped engine, second key untouched by primary, peer succeeded on second, 3 roots 3 first-attempts");
    Ok(())
}
