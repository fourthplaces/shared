//! Verifies that empty `durable` claim probes (with and without `PgRootSource`) commit cleanly
//! instead of inflating `pg_stat_database.xact_rollback`, while any dirty `PgRootSource` that
//! writes before returning `Ok(None)` is still rolled back.
#![cfg(feature = "pg")]
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::let_underscore_must_use
)]

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use durable::{durable, migrate, pg_store, Ctx, Error, Event, Failure, Key, PgRootSource};
use serde::{Deserialize, Serialize};
use sqlx::{Connection, PgConnection, PgPool};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Tick {
    id: u64,
}

impl Event for Tick {
    const NAME: &'static str = "idle_rollback_tick";
}

#[durable::handler(name = "idle_rollback_tick")]
async fn handle_tick(_ev: Arc<Tick>, _ctx: Ctx<()>) -> Result<(), Failure> {
    Ok(())
}

struct ReadOnlySource {
    calls: Arc<AtomicUsize>,
}

#[async_trait]
impl PgRootSource for ReadOnlySource {
    type Event = Tick;

    async fn take(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        _deployment: &str,
    ) -> Result<Option<(Key, Self::Event)>, Error> {
        // Pure read-only query, no XID assigned.
        let _: (i32,) = sqlx::query_as("SELECT 1").fetch_one(&mut **tx).await?;
        self.calls.fetch_add(1, Ordering::SeqCst);
        Ok(None)
    }
}

struct DirtyNoneSource {
    wrote: Arc<AtomicBool>,
}

#[async_trait]
impl PgRootSource for DirtyNoneSource {
    type Event = Tick;

    async fn take(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        _deployment: &str,
    ) -> Result<Option<(Key, Self::Event)>, Error> {
        if !self.wrote.swap(true, Ordering::SeqCst) {
            sqlx::query("INSERT INTO scratch_dirty_check (val) VALUES ('must_rollback')")
                .execute(&mut **tx)
                .await?;
        }
        Ok(None)
    }
}

async fn xact_rollbacks(pool: &PgPool) -> i64 {
    // Force stats flush for deterministic reading in PG16.
    let _: () = sqlx::query_scalar("SELECT pg_stat_force_next_flush()")
        .fetch_one(pool)
        .await
        .unwrap();
    sqlx::query_scalar(
        "SELECT xact_rollback FROM pg_stat_database WHERE datname = current_database()",
    )
    .fetch_one(pool)
    .await
    .unwrap()
}

#[tokio::test]
#[ignore = "needs TEST_DATABASE_URL"]
async fn idle_claim_probes_do_not_increment_xact_rollback_and_dirty_source_rolls_back() {
    let base_url = std::env::var("TEST_DATABASE_URL").expect("TEST_DATABASE_URL");
    let db_name = format!("durable_t_{}", Uuid::new_v4().simple());
    let mut admin = PgConnection::connect(&base_url).await.unwrap();
    sqlx::query(&format!("CREATE DATABASE {db_name}"))
        .execute(&mut admin)
        .await
        .unwrap();
    let (head, _) = base_url.rsplit_once('/').expect("db url with path");
    let db_url = format!("{head}/{db_name}");

    let pool = PgPool::connect(&db_url).await.unwrap();
    migrate(&pool).await.unwrap();
    sqlx::query("CREATE TABLE scratch_dirty_check (val text NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();

    // 1) Engine without PgRootSource: run idle for ~600 ms (~6+ empty CLAIM probes).
    let before_plain = xact_rollbacks(&pool).await;
    let engine = durable(pg_store(pool.clone()), ())
        .deployment("idle-plain")
        .concurrency(2)
        .handle::<Tick>(handle_tick)
        .start()
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(600)).await;
    drop(engine);
    tokio::time::sleep(Duration::from_millis(150)).await;
    let after_plain = xact_rollbacks(&pool).await;
    assert_eq!(
        after_plain, before_plain,
        "idle claim probes without PgRootSource must commit (0 rollbacks)"
    );

    // 2) Engine with read-only PgRootSource returning Ok(None): >= 10 probes, 0 rollbacks.
    let calls = Arc::new(AtomicUsize::new(0));
    let before_source = xact_rollbacks(&pool).await;
    let engine = durable(pg_store(pool.clone()), ())
        .deployment("idle-source")
        .concurrency(2)
        .handle::<Tick>(handle_tick)
        .start_from_pg(ReadOnlySource {
            calls: calls.clone(),
        })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while calls.load(Ordering::SeqCst) < 10 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    drop(engine);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(
        calls.load(Ordering::SeqCst) >= 10,
        "expected >= 10 idle PgRootSource polls, got {}",
        calls.load(Ordering::SeqCst)
    );
    let after_source = xact_rollbacks(&pool).await;
    assert_eq!(
        after_source, before_source,
        "read-only PgRootSource returning Ok(None) must not increment xact_rollback"
    );

    // 3) Dirty PgRootSource that writes before returning Ok(None) MUST still be rolled back.
    let wrote = Arc::new(AtomicBool::new(false));
    let engine = durable(pg_store(pool.clone()), ())
        .deployment("dirty-source")
        .concurrency(1)
        .handle::<Tick>(handle_tick)
        .start_from_pg(DirtyNoneSource {
            wrote: wrote.clone(),
        })
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !wrote.load(Ordering::SeqCst) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    drop(engine);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(wrote.load(Ordering::SeqCst), "dirty source never ran");
    let dirty_rows: i64 = sqlx::query_scalar("SELECT count(*) FROM scratch_dirty_check")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(
        dirty_rows, 0,
        "writes performed by a PgRootSource returning Ok(None) must be rolled back"
    );

    pool.close().await;
    sqlx::query(&format!("DROP DATABASE IF EXISTS {db_name} WITH (FORCE)"))
        .execute(&mut admin)
        .await
        .unwrap();
}
