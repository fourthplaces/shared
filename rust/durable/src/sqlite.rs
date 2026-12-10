use crate::{
    journal::Entry, store::*, Error, EventId, Failure, Key, Outcome, Receipt, Status,
};
use async_trait::async_trait;
use clock::Clock;
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde_json::Value;
use std::{
    path::Path,
    sync::{Arc, Mutex},
};
use uuid::Uuid;

const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS durable_deployment (
    id TEXT PRIMARY KEY CHECK (length(id) > 0),
    routes TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS durable_root (
    key TEXT PRIMARY KEY,
    event TEXT NOT NULL UNIQUE,
    event_name TEXT NOT NULL,
    payload TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS durable_event (
    id TEXT PRIMARY KEY,
    root_key TEXT NOT NULL REFERENCES durable_root(key),
    deployment TEXT NOT NULL REFERENCES durable_deployment(id),
    name TEXT NOT NULL,
    payload TEXT NOT NULL,
    parent TEXT,
    ordinary_pending INTEGER NOT NULL CHECK (ordinary_pending >= 0),
    completion_pending INTEGER NOT NULL CHECK (completion_pending >= 0),
    prerequisite_failed INTEGER,
    failed INTEGER NOT NULL DEFAULT 0,
    settled INTEGER NOT NULL DEFAULT 0
);
CREATE TABLE IF NOT EXISTS durable_delivery (
    id TEXT PRIMARY KEY,
    queue_order INTEGER NOT NULL,
    event TEXT NOT NULL REFERENCES durable_event(id),
    handler TEXT NOT NULL,
    completion INTEGER NOT NULL,
    max_attempts INTEGER NOT NULL CHECK (max_attempts BETWEEN 1 AND 4294967295),
    attempts INTEGER NOT NULL DEFAULT 0 CHECK (attempts BETWEEN 0 AND 4294967295),
    state TEXT NOT NULL CHECK (state IN ('waiting', 'ready', 'running', 'body_done', 'finished')),
    token TEXT,
    lease_until_ms INTEGER,
    available_at_ms INTEGER,
    failure TEXT,
    children INTEGER NOT NULL DEFAULT 0 CHECK (children >= 0),
    child_failed INTEGER NOT NULL DEFAULT 0,
    body_failed INTEGER NOT NULL DEFAULT 0,
    journal_length INTEGER NOT NULL DEFAULT 0 CHECK (journal_length >= 0),
    UNIQUE(event, handler, completion),
    CHECK ((state = 'running') = (token IS NOT NULL AND lease_until_ms IS NOT NULL)),
    CHECK (state <> 'finished' OR children = 0)
);
CREATE INDEX IF NOT EXISTS durable_delivery_queue
    ON durable_delivery(queue_order) WHERE state = 'ready';
CREATE INDEX IF NOT EXISTS durable_delivery_queue_order_all
    ON durable_delivery(queue_order);
CREATE INDEX IF NOT EXISTS durable_delivery_expiry
    ON durable_delivery(lease_until_ms) WHERE state = 'running';
CREATE INDEX IF NOT EXISTS durable_event_deployment ON durable_event(deployment);
CREATE INDEX IF NOT EXISTS durable_event_parent ON durable_event(parent);
CREATE TABLE IF NOT EXISTS durable_journal (
    delivery TEXT NOT NULL REFERENCES durable_delivery(id),
    position INTEGER NOT NULL CHECK (position >= 0),
    value TEXT NOT NULL,
    PRIMARY KEY(delivery, position)
);
CREATE TABLE IF NOT EXISTS durable_attempt (
    sequence INTEGER PRIMARY KEY AUTOINCREMENT,
    delivery TEXT NOT NULL REFERENCES durable_delivery(id),
    root_key TEXT NOT NULL REFERENCES durable_root(key),
    token TEXT NOT NULL UNIQUE,
    number INTEGER NOT NULL CHECK (number BETWEEN 1 AND 4294967295),
    outcome TEXT NOT NULL,
    started_at_ms INTEGER NOT NULL,
    ended_at_ms INTEGER,
    UNIQUE(delivery, number)
);
CREATE INDEX IF NOT EXISTS durable_attempt_history ON durable_attempt(root_key, sequence);
"#;

/// Runs the idempotent SQLite schema migration on an open connection.
pub fn migrate_sqlite(conn: &Connection) -> Result<(), Error> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA busy_timeout = 5000;",
    )?;
    conn.execute_batch(SCHEMA)?;
    let has_available_at: bool = conn
        .prepare("PRAGMA table_info(durable_delivery)")?
        .query_map([], |row| row.get::<_, String>(1))?
        .collect::<Result<Vec<_>, _>>()?
        .iter()
        .any(|col| col == "available_at_ms");
    if !has_available_at {
        conn.execute(
            "ALTER TABLE durable_delivery ADD COLUMN available_at_ms INTEGER",
            [],
        )?;
    }
    Ok(())
}

/// Opens (or creates) a durable SQLite store at `path` and migrates its tables.
pub fn sqlite_store(path: impl AsRef<Path>, clock: Clock) -> Result<Store, Error> {
    let conn = Connection::open(path)?;
    sqlite_store_from_connection(conn, clock)
}

/// Builds a durable SQLite store from an already-opened `rusqlite::Connection`
/// (including `Connection::open_in_memory()` for tests) and migrates its tables.
pub fn sqlite_store_from_connection(conn: Connection, clock: Clock) -> Result<Store, Error> {
    migrate_sqlite(&conn)?;
    Ok(Store {
        inner: StoreInner::Sqlite(Arc::new(Sqlite {
            conn: Arc::new(Mutex::new(conn)),
            clock,
        })),
    })
}

pub(crate) struct Sqlite {
    conn: Arc<Mutex<Connection>>,
    clock: Clock,
}

impl Sqlite {
    fn now_ms(&self) -> i64 {
        self.clock.now().timestamp_millis()
    }

    async fn with_tx<T, F>(&self, f: F) -> Result<T, Error>
    where
        T: Send + 'static,
        F: FnOnce(&Transaction<'_>, i64) -> Result<T, Error> + Send + 'static,
    {
        let conn = Arc::clone(&self.conn);
        let now_ms = self.now_ms();
        tokio::task::spawn_blocking(move || {
            let mut guard = conn
                .lock()
                .map_err(|error| Error::Invariant(format!("sqlite store lock poisoned: {error}")))?;
            let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;
            let out = f(&tx, now_ms)?;
            tx.commit()?;
            Ok(out)
        })
        .await
        .map_err(|error| Error::Storage(format!("sqlite blocking task failed: {error}")))?
    }
}

fn invariant(message: &str) -> Error {
    Error::Invariant(message.into())
}

fn parse_uuid(raw: &str) -> Result<Uuid, Error> {
    Uuid::parse_str(raw).map_err(|error| Error::Invariant(format!("invalid uuid `{raw}`: {error}")))
}

fn u64_to_i64(value: u64) -> Result<i64, Error> {
    i64::try_from(value).map_err(|err| Error::Invariant(format!("u64 exceeds SQLite i64 range: {err}")))
}

fn i64_to_u64(value: i64) -> Result<u64, Error> {
    u64::try_from(value).map_err(|err| Error::Invariant(format!("negative SQLite integer where u64 expected: {err}")))
}

fn i64_to_u32(value: i64) -> Result<u32, Error> {
    u32::try_from(value).map_err(|err| Error::Invariant(format!("SQLite integer out of u32 range: {err}")))
}

fn next_queue_order(tx: &Transaction<'_>) -> Result<i64, Error> {
    let max: i64 = tx.query_row(
        "SELECT COALESCE(MAX(queue_order), 0) FROM durable_delivery",
        [],
        |row| row.get(0),
    )?;
    max.checked_add(1)
        .ok_or_else(|| invariant("queue_order overflow"))
}

struct CurrentDelivery {
    event: Uuid,
    attempts: u32,
    max_attempts: u32,
    failure: Option<Failure>,
    journal_length: u64,
}

struct RawCurrentRow {
    state: String,
    token: Option<String>,
    lease_until_ms: Option<i64>,
    failure_raw: Option<String>,
    event_raw: String,
    attempts: i64,
    max_attempts: i64,
    journal_len: i64,
}

fn current(
    tx: &Transaction<'_>,
    claim: &Claim,
    allow_failed: bool,
    now_ms: i64,
) -> Result<CurrentDelivery, Error> {
    let row: Option<RawCurrentRow> = tx
        .query_row(
            "SELECT state, token, lease_until_ms, failure, event, attempts, max_attempts, journal_length
             FROM durable_delivery WHERE id = ?1",
            params![claim.delivery.to_string()],
            |r| {
                Ok(RawCurrentRow {
                    state: r.get(0)?,
                    token: r.get(1)?,
                    lease_until_ms: r.get(2)?,
                    failure_raw: r.get(3)?,
                    event_raw: r.get(4)?,
                    attempts: r.get(5)?,
                    max_attempts: r.get(6)?,
                    journal_len: r.get(7)?,
                })
            },
        )
        .optional()?;
    let Some(RawCurrentRow {
        state,
        token,
        lease_until_ms,
        failure_raw,
        event_raw,
        attempts,
        max_attempts,
        journal_len,
    }) = row
    else {
        return Err(Error::LostOwnership);
    };
    let expected_token = claim.token.to_string();
    if state != "running"
        || token.as_deref() != Some(expected_token.as_str())
        || lease_until_ms.is_none_or(|until| until <= now_ms)
    {
        return Err(Error::LostOwnership);
    }
    let failure: Option<Failure> = match failure_raw {
        Some(raw) => Some(serde_json::from_str(&raw)?),
        None => None,
    };
    if !allow_failed && failure.is_some() {
        return Err(Error::LostOwnership);
    }
    Ok(CurrentDelivery {
        event: parse_uuid(&event_raw)?,
        attempts: i64_to_u32(attempts)?,
        max_attempts: i64_to_u32(max_attempts)?,
        failure,
        journal_length: i64_to_u64(journal_len)?,
    })
}

fn finish_delivery(tx: &Transaction<'_>, delivery_id: Uuid) -> Result<Option<Uuid>, Error> {
    let row: Option<(String, i64, String, i64, i64, i64)> = tx
        .query_row(
            "SELECT state, children, event, completion, body_failed, child_failed
             FROM durable_delivery WHERE id = ?1",
            params![delivery_id.to_string()],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?)),
        )
        .optional()?;
    let (state, children, event_raw, completion, body_failed, child_failed) =
        row.ok_or_else(|| invariant("missing delivery"))?;
    if state != "body_done" || children != 0 {
        return Ok(None);
    }
    tx.execute(
        "UPDATE durable_delivery SET state = 'finished' WHERE id = ?1",
        params![delivery_id.to_string()],
    )?;
    let event_id = parse_uuid(&event_raw)?;
    let failed = i64::from(body_failed != 0 || child_failed != 0);
    if completion != 0 {
        tx.execute(
            "UPDATE durable_event
             SET completion_pending = completion_pending - 1,
                 failed = CASE WHEN failed != 0 OR ?2 != 0 THEN 1 ELSE 0 END
             WHERE id = ?1",
            params![event_id.to_string(), failed],
        )?;
    } else {
        tx.execute(
            "UPDATE durable_event
             SET ordinary_pending = ordinary_pending - 1,
                 failed = CASE WHEN failed != 0 OR ?2 != 0 THEN 1 ELSE 0 END
             WHERE id = ?1",
            params![event_id.to_string(), failed],
        )?;
    }
    Ok(Some(event_id))
}

struct PropagateRow {
    ordinary: i64,
    completion: i64,
    prerequisite: Option<i64>,
    failed: i64,
    settled: i64,
    parent_raw: Option<String>,
}

fn propagate(tx: &Transaction<'_>, mut event_id: Uuid) -> Result<(), Error> {
    loop {
        let row: Option<PropagateRow> = tx
            .query_row(
                "SELECT ordinary_pending, completion_pending, prerequisite_failed, failed, settled, parent
                 FROM durable_event WHERE id = ?1",
                params![event_id.to_string()],
                |r| {
                    Ok(PropagateRow {
                        ordinary: r.get(0)?,
                        completion: r.get(1)?,
                        prerequisite: r.get(2)?,
                        failed: r.get(3)?,
                        settled: r.get(4)?,
                        parent_raw: r.get(5)?,
                    })
                },
            )
            .optional()?;
        let PropagateRow {
            ordinary,
            completion,
            prerequisite,
            failed,
            settled,
            parent_raw,
        } = row.ok_or_else(|| invariant("missing event"))?;
        if ordinary == 0 && prerequisite.is_none() {
            tx.execute(
                "UPDATE durable_event SET prerequisite_failed = failed WHERE id = ?1",
                params![event_id.to_string()],
            )?;
            let waiting_ids: Vec<String> = {
                let mut stmt = tx.prepare(
                    "SELECT id FROM durable_delivery
                     WHERE event = ?1 AND state = 'waiting'
                     ORDER BY queue_order ASC",
                )?;
                let rows = stmt.query_map(params![event_id.to_string()], |r| r.get(0))?;
                let mut ids = Vec::new();
                for r in rows {
                    ids.push(r?);
                }
                ids
            };
            for did in waiting_ids {
                let order = next_queue_order(tx)?;
                tx.execute(
                    "UPDATE durable_delivery SET state = 'ready', queue_order = ?2 WHERE id = ?1",
                    params![did, order],
                )?;
            }
        }
        if settled != 0 || ordinary != 0 || completion != 0 {
            return Ok(());
        }
        tx.execute(
            "UPDATE durable_event SET settled = 1 WHERE id = ?1",
            params![event_id.to_string()],
        )?;
        let Some(parent_str) = parent_raw else {
            return Ok(());
        };
        let parent_id = parse_uuid(&parent_str)?;
        tx.execute(
            "UPDATE durable_delivery
             SET children = children - 1,
                 child_failed = CASE WHEN child_failed != 0 OR ?2 != 0 THEN 1 ELSE 0 END
             WHERE id = ?1",
            params![parent_id.to_string(), failed],
        )?;
        match finish_delivery(tx, parent_id)? {
            Some(next_event) => event_id = next_event,
            None => return Ok(()),
        }
    }
}

fn add_event(
    tx: &Transaction<'_>,
    build: &str,
    key: Key,
    id: Uuid,
    name: &str,
    payload: &Value,
    parent: Option<Uuid>,
) -> Result<(), Error> {
    let routes_raw: Option<String> = tx
        .query_row(
            "SELECT routes FROM durable_deployment WHERE id = ?1",
            params![build],
            |r| r.get(0),
        )
        .optional()?;
    let routes_raw = routes_raw.ok_or_else(|| Error::Registration("deployment was not started".into()))?;
    let all_routes: Vec<Route> = serde_json::from_str(&routes_raw)?;
    let matching: Vec<Route> = all_routes.into_iter().filter(|r| r.event == name).collect();

    let mut ordinary_pending: i64 = 0;
    let mut completion_pending: i64 = 0;
    for r in &matching {
        if r.completion {
            completion_pending += 1;
        } else {
            ordinary_pending += 1;
        }
    }
    let payload_str = serde_json::to_string(payload)?;
    tx.execute(
        "INSERT INTO durable_event
         (id, root_key, deployment, name, payload, parent, ordinary_pending, completion_pending, prerequisite_failed, failed, settled)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, 0, 0)",
        params![
            id.to_string(),
            key.to_string(),
            build,
            name,
            payload_str,
            parent.map(|p| p.to_string()),
            ordinary_pending,
            completion_pending,
        ],
    )?;
    for r in matching {
        let delivery_id = Uuid::new_v4();
        let state = if r.completion { "waiting" } else { "ready" };
        let order = next_queue_order(tx)?;
        tx.execute(
            "INSERT INTO durable_delivery
             (id, queue_order, event, handler, completion, max_attempts, attempts, state, token, lease_until_ms, failure, children, child_failed, body_failed, journal_length)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, 0, ?7, NULL, NULL, NULL, 0, 0, 0, 0)",
            params![
                delivery_id.to_string(),
                order,
                id.to_string(),
                r.handler,
                i64::from(r.completion),
                i64::from(r.max_attempts),
                state,
            ],
        )?;
    }
    propagate(tx, id)
}

#[async_trait]
impl Backend for Sqlite {
    async fn register(&self, build: &str, routes: &[Route]) -> Result<(), Error> {
        let build = build.to_string();
        let routes = routes.to_vec();
        let encoded = serde_json::to_string(&routes)?;
        self.with_tx(move |tx, _| {
            let existing: Option<String> = tx
                .query_row(
                    "SELECT routes FROM durable_deployment WHERE id = ?1",
                    params![build],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(raw) = existing {
                let saved: Vec<Route> = serde_json::from_str(&raw)?;
                if saved != routes {
                    return Err(Error::Registration(
                        "deployment has different registrations".into(),
                    ));
                }
            } else {
                tx.execute(
                    "INSERT INTO durable_deployment(id, routes) VALUES (?1, ?2)",
                    params![build, encoded],
                )?;
            }
            Ok(())
        })
        .await
    }

    async fn admit(
        &self,
        build: &str,
        key: Key,
        event: &str,
        payload: Value,
    ) -> Result<Receipt, Error> {
        let build = build.to_string();
        let event = event.to_string();
        self.with_tx(move |tx, _| {
            let existing: Option<(String, String, String)> = tx
                .query_row(
                    "SELECT event, event_name, payload FROM durable_root WHERE key = ?1",
                    params![key.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if let Some((event_raw, existing_name, existing_payload_raw)) = existing {
                let existing_payload: Value = serde_json::from_str(&existing_payload_raw)?;
                if existing_name != event || existing_payload != payload {
                    return Err(Error::Conflict);
                }
                return Ok(receipt(key, parse_uuid(&event_raw)?));
            }
            let event_id = Uuid::new_v4();
            let payload_str = serde_json::to_string(&payload)?;
            // Verify deployment exists before writing root.
            let deployed: Option<String> = tx
                .query_row(
                    "SELECT id FROM durable_deployment WHERE id = ?1",
                    params![build],
                    |r| r.get(0),
                )
                .optional()?;
            if deployed.is_none() {
                return Err(Error::Registration("deployment was not started".into()));
            }
            tx.execute(
                "INSERT INTO durable_root(key, event, event_name, payload) VALUES (?1, ?2, ?3, ?4)",
                params![key.to_string(), event_id.to_string(), event, payload_str],
            )?;
            add_event(tx, &build, key, event_id, &event, &payload, None)?;
            Ok(receipt(key, event_id))
        })
        .await
    }

    async fn claim(&self, build: &str) -> Result<Option<Claim>, Error> {
        let build = build.to_string();
        self.with_tx(move |tx, now_ms| {
            // 1. Reclaim expired leases for this deployment.
            let expired: Vec<(String, String, i64, i64, Option<String>)> = {
                let mut stmt = tx.prepare(
                    "SELECT d.id, d.token, d.attempts, d.max_attempts, d.failure
                     FROM durable_delivery d
                     JOIN durable_event e ON e.id = d.event
                     WHERE d.state = 'running' AND d.lease_until_ms <= ?1 AND e.deployment = ?2
                     ORDER BY d.lease_until_ms ASC",
                )?;
                let rows = stmt.query_map(params![now_ms, build], |r| {
                    Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                })?;
                let mut list = Vec::new();
                for r in rows {
                    list.push(r?);
                }
                list
            };
            for (delivery_raw, token_raw, attempts, max_attempts, failure_raw) in expired {
                let delivery_id = parse_uuid(&delivery_raw)?;
                let failure: Option<Failure> = match failure_raw {
                    Some(raw) => Some(serde_json::from_str(&raw)?),
                    None => None,
                };
                let outcome = failure
                    .clone()
                    .map(AttemptOutcome::Failed)
                    .unwrap_or(AttemptOutcome::Interrupted);
                let outcome_str = serde_json::to_string(&outcome)?;
                tx.execute(
                    "UPDATE durable_attempt SET outcome = ?2, ended_at_ms = ?3 WHERE token = ?1",
                    params![token_raw, outcome_str, now_ms],
                )?;
                let can_retry = attempts < max_attempts
                    && failure.as_ref().is_none_or(|f| f.class.is_retryable());
                if can_retry {
                    let order = next_queue_order(tx)?;
                    let available_at_ms: Option<i64> = failure
                        .as_ref()
                        .and_then(|f| f.class.retry_delay())
                        .filter(|d| !d.is_zero())
                        .map(|d| now_ms.saturating_add(i64::try_from(d.as_millis()).unwrap_or(i64::MAX)));
                    tx.execute(
                        "UPDATE durable_delivery
                         SET state = 'ready', token = NULL, lease_until_ms = NULL, failure = NULL, available_at_ms = ?3, queue_order = ?2
                         WHERE id = ?1",
                        params![delivery_raw, order, available_at_ms],
                    )?;
                } else {
                    tx.execute(
                        "UPDATE durable_delivery
                         SET state = 'body_done', body_failed = 1, token = NULL, lease_until_ms = NULL, available_at_ms = NULL
                         WHERE id = ?1",
                        params![delivery_raw],
                    )?;
                    if let Some(event_id) = finish_delivery(tx, delivery_id)? {
                        propagate(tx, event_id)?;
                    }
                }
            }

            // 2. Claim the earliest ready delivery for this deployment whose backoff has elapsed.
            let next: Option<(String, String, i64, i64, String, String, String, Option<i64>)> = tx
                .query_row(
                    "SELECT d.id, d.handler, d.completion, d.attempts, e.root_key, e.name, e.payload, e.prerequisite_failed
                     FROM durable_delivery d
                     JOIN durable_event e ON e.id = d.event
                     WHERE d.state = 'ready' AND (d.available_at_ms IS NULL OR d.available_at_ms <= ?2) AND e.deployment = ?1
                     ORDER BY d.queue_order ASC
                     LIMIT 1",
                    params![build, now_ms],
                    |r| {
                        Ok((
                            r.get(0)?,
                            r.get(1)?,
                            r.get(2)?,
                            r.get(3)?,
                            r.get(4)?,
                            r.get(5)?,
                            r.get(6)?,
                            r.get(7)?,
                        ))
                    },
                )
                .optional()?;
            let Some((
                delivery_raw,
                handler,
                completion_int,
                attempts,
                root_key_raw,
                event_name,
                payload_raw,
                prerequisite_failed,
            )) = next
            else {
                return Ok(None);
            };
            let completion = completion_int != 0;
            let prerequisite = if completion {
                let failed = prerequisite_failed
                    .ok_or_else(|| invariant("completion prerequisite missing"))?
                    != 0;
                Outcome::from_failed(failed)
            } else {
                Outcome::Succeeded
            };
            let delivery_id = parse_uuid(&delivery_raw)?;
            let token = Uuid::new_v4();
            let until_ms = now_ms
                .checked_add(LEASE_SECONDS.saturating_mul(1_000))
                .ok_or_else(|| invariant("lease timestamp overflow"))?;
            let next_attempt = attempts + 1;
            let running_str = serde_json::to_string(&AttemptOutcome::Running)?;
            tx.execute(
                "UPDATE durable_delivery
                 SET state = 'running', token = ?2, lease_until_ms = ?3, available_at_ms = NULL, attempts = ?4, failure = NULL
                 WHERE id = ?1",
                params![delivery_raw, token.to_string(), until_ms, next_attempt],
            )?;
            tx.execute(
                "INSERT INTO durable_attempt(delivery, root_key, token, number, outcome, started_at_ms)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![
                    delivery_raw,
                    root_key_raw,
                    token.to_string(),
                    next_attempt,
                    running_str,
                    now_ms,
                ],
            )?;
            let payload: Value = serde_json::from_str(&payload_raw)?;
            Ok(Some(Claim {
                delivery: delivery_id,
                token,
                handler,
                event: event_name,
                payload,
                completion,
                prerequisite,
            }))
        })
        .await
    }

    async fn renew(&self, claim: &Claim) -> Result<(), Error> {
        let claim = claim.clone();
        self.with_tx(move |tx, now_ms| {
            current(tx, &claim, true, now_ms)?;
            let until_ms = now_ms
                .checked_add(LEASE_SECONDS.saturating_mul(1_000))
                .ok_or_else(|| invariant("lease timestamp overflow"))?;
            tx.execute(
                "UPDATE durable_delivery SET lease_until_ms = ?2 WHERE id = ?1",
                params![claim.delivery.to_string(), until_ms],
            )?;
            Ok(())
        })
        .await
    }

    async fn read(&self, claim: &Claim, position: u64) -> Result<Option<Entry>, Error> {
        let claim = claim.clone();
        self.with_tx(move |tx, now_ms| {
            let d = current(tx, &claim, false, now_ms)?;
            if position > d.journal_length {
                return Err(Error::ReplayMismatch);
            }
            let raw: Option<String> = tx
                .query_row(
                    "SELECT value FROM durable_journal WHERE delivery = ?1 AND position = ?2",
                    params![claim.delivery.to_string(), u64_to_i64(position)?],
                    |r| r.get(0),
                )
                .optional()?;
            match raw {
                Some(text) => Ok(Some(serde_json::from_str(&text)?)),
                None => Ok(None),
            }
        })
        .await
    }

    async fn save(&self, claim: &Claim, position: u64, value: Value) -> Result<(), Error> {
        let claim = claim.clone();
        let entry_str = serde_json::to_string(&Entry::Returned(value))?;
        self.with_tx(move |tx, now_ms| {
            let d = current(tx, &claim, false, now_ms)?;
            if position != d.journal_length {
                return Err(Error::ReplayMismatch);
            }
            tx.execute(
                "INSERT INTO durable_journal(delivery, position, value) VALUES (?1, ?2, ?3)",
                params![claim.delivery.to_string(), u64_to_i64(position)?, entry_str],
            )?;
            tx.execute(
                "UPDATE durable_delivery SET journal_length = journal_length + 1 WHERE id = ?1",
                params![claim.delivery.to_string()],
            )?;
            Ok(())
        })
        .await
    }

    async fn emit(
        &self,
        claim: &Claim,
        position: u64,
        event: &str,
        payload: Value,
    ) -> Result<Receipt, Error> {
        let claim = claim.clone();
        let event = event.to_string();
        self.with_tx(move |tx, now_ms| {
            let d = current(tx, &claim, false, now_ms)?;
            let existing: Option<String> = tx
                .query_row(
                    "SELECT value FROM durable_journal WHERE delivery = ?1 AND position = ?2",
                    params![claim.delivery.to_string(), u64_to_i64(position)?],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(raw) = existing {
                let entry: Entry = serde_json::from_str(&raw)?;
                let Entry::Emitted(id) = entry else {
                    return Err(Error::ReplayMismatch);
                };
                let ev: Option<(String, String, String)> = tx
                    .query_row(
                        "SELECT root_key, name, payload FROM durable_event WHERE id = ?1",
                        params![id.0.to_string()],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                    )
                    .optional()?;
                let (root_key_raw, existing_name, existing_payload_raw) =
                    ev.ok_or_else(|| invariant("missing journal event"))?;
                let existing_payload: Value = serde_json::from_str(&existing_payload_raw)?;
                if existing_name != event || existing_payload != payload {
                    return Err(Error::ReplayMismatch);
                }
                return Ok(receipt(Key::from_uuid(parse_uuid(&root_key_raw)?), id.0));
            }
            if position != d.journal_length {
                return Err(Error::ReplayMismatch);
            }
            let (root_key_raw, build): (String, String) = tx
                .query_row(
                    "SELECT root_key, deployment FROM durable_event WHERE id = ?1",
                    params![d.event.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or_else(|| invariant("missing parent event"))?;
            let root_key = Key::from_uuid(parse_uuid(&root_key_raw)?);
            let child_id = Uuid::new_v4();
            let entry_str = serde_json::to_string(&Entry::Emitted(EventId(child_id)))?;
            tx.execute(
                "INSERT INTO durable_journal(delivery, position, value) VALUES (?1, ?2, ?3)",
                params![claim.delivery.to_string(), u64_to_i64(position)?, entry_str],
            )?;
            tx.execute(
                "UPDATE durable_delivery
                 SET children = children + 1, journal_length = journal_length + 1
                 WHERE id = ?1",
                params![claim.delivery.to_string()],
            )?;
            add_event(
                tx,
                &build,
                root_key,
                child_id,
                &event,
                &payload,
                Some(claim.delivery),
            )?;
            Ok(receipt(root_key, child_id))
        })
        .await
    }

    async fn poison(&self, claim: &Claim, failure: &Failure) -> Result<(), Error> {
        let claim = claim.clone();
        let failure = failure.clone();
        self.with_tx(move |tx, now_ms| {
            let d = current(tx, &claim, true, now_ms)?;
            let effective = match d.failure {
                Some(existing) => existing,
                None => {
                    let raw = serde_json::to_string(&failure)?;
                    tx.execute(
                        "UPDATE durable_delivery SET failure = ?2 WHERE id = ?1",
                        params![claim.delivery.to_string(), raw],
                    )?;
                    failure.clone()
                }
            };
            let outcome_str = serde_json::to_string(&AttemptOutcome::Failed(effective))?;
            tx.execute(
                "UPDATE durable_attempt SET outcome = ?2 WHERE token = ?1",
                params![claim.token.to_string(), outcome_str],
            )?;
            Ok(())
        })
        .await
    }

    async fn finish(
        &self,
        claim: &Claim,
        result: Result<(), Failure>,
        position: u64,
    ) -> Result<(), Error> {
        let claim = claim.clone();
        self.with_tx(move |tx, now_ms| {
            let d = current(tx, &claim, true, now_ms)?;
            let result = if let Some(failure) = d.failure {
                Err(failure)
            } else if result.is_ok() && position != d.journal_length {
                Err(Failure::permanent(Error::ReplayMismatch))
            } else {
                result
            };
            let attempt_outcome = match &result {
                Ok(()) => AttemptOutcome::Succeeded,
                Err(failure) => AttemptOutcome::Failed(failure.clone()),
            };
            let outcome_str = serde_json::to_string(&attempt_outcome)?;
            tx.execute(
                "UPDATE durable_attempt SET outcome = ?2, ended_at_ms = ?3 WHERE token = ?1",
                params![claim.token.to_string(), outcome_str, now_ms],
            )?;
            if let Some(delay) = (d.attempts < d.max_attempts)
                .then(|| result.as_ref().err().and_then(|f| f.class.retry_delay()))
                .flatten()
            {
                let order = next_queue_order(tx)?;
                let available_at_ms: Option<i64> = (!delay.is_zero()).then(|| {
                    now_ms.saturating_add(i64::try_from(delay.as_millis()).unwrap_or(i64::MAX))
                });
                tx.execute(
                    "UPDATE durable_delivery
                     SET state = 'ready', token = NULL, lease_until_ms = NULL, failure = NULL, available_at_ms = ?3, queue_order = ?2
                     WHERE id = ?1",
                    params![claim.delivery.to_string(), order, available_at_ms],
                )?;
            } else {
                let body_failed = i64::from(result.is_err());
                tx.execute(
                    "UPDATE durable_delivery
                     SET state = 'body_done', token = NULL, lease_until_ms = NULL, available_at_ms = NULL, body_failed = ?2
                     WHERE id = ?1",
                    params![claim.delivery.to_string(), body_failed],
                )?;
                if let Some(event_id) = finish_delivery(tx, claim.delivery)? {
                    propagate(tx, event_id)?;
                }
            }
            Ok(())
        })
        .await
    }

    async fn status(&self, key: Key) -> Result<Status, Error> {
        self.with_tx(move |tx, _| {
            let row: Option<(i64, i64)> = tx
                .query_row(
                    "SELECT e.settled, e.failed
                     FROM durable_root r
                     JOIN durable_event e ON e.id = r.event
                     WHERE r.key = ?1",
                    params![key.to_string()],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((settled, failed)) = row else {
                return Err(Error::UnknownKey);
            };
            Ok(if settled != 0 {
                Status::Settled(Outcome::from_failed(failed != 0))
            } else {
                Status::Running
            })
        })
        .await
    }

    async fn history(&self, key: Key, after: u64, limit: u32) -> Result<HistoryPage, Error> {
        check_page(limit)?;
        self.with_tx(move |tx, _| {
            let exists: Option<String> = tx
                .query_row(
                    "SELECT key FROM durable_root WHERE key = ?1",
                    params![key.to_string()],
                    |r| r.get(0),
                )
                .optional()?;
            if exists.is_none() {
                return Err(Error::UnknownKey);
            }
            let fetch_limit = i64::from(limit) + 1;
            let mut stmt = tx.prepare(
                "SELECT a.sequence, a.delivery, a.number, a.outcome, d.handler
                 FROM durable_attempt a
                 JOIN durable_delivery d ON d.id = a.delivery
                 WHERE a.root_key = ?1 AND a.sequence > ?2
                 ORDER BY a.sequence ASC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(
                params![key.to_string(), u64_to_i64(after)?, fetch_limit],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                    ))
                },
            )?;
            let mut attempts = Vec::new();
            for row in rows {
                let (seq, delivery_raw, number, outcome_raw, handler) = row?;
                attempts.push(Attempt {
                    sequence: i64_to_u64(seq)?,
                    delivery: parse_uuid(&delivery_raw)?,
                    handler,
                    number: i64_to_u32(number)?,
                    outcome: serde_json::from_str(&outcome_raw)?,
                });
            }
            let more = attempts.len() > limit as usize;
            if more {
                let _ = attempts.pop();
            }
            let next = if more {
                attempts.last().map(|a| a.sequence)
            } else {
                None
            };
            Ok(HistoryPage { attempts, next })
        })
        .await
    }
}

impl crate::Execution {
    /// Checks current execution authority inside the caller's SQLite transaction before writing
    /// domain state, rejecting stale or expired deliveries with `Error::LostOwnership`.
    pub fn check_current_in_sqlite(&self, tx: &Transaction<'_>) -> Result<(), Error> {
        let StoreInner::Sqlite(sqlite) = &self.store.inner else {
            return Err(Error::Storage("this operation requires a SQLite store".into()));
        };
        current(tx, &self.claim, false, sqlite.now_ms())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{durable, Ctx, Event, Settled};
    use serde::{Deserialize, Serialize};
    use serde_json::json;
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    fn route(event: &str, completion: bool, attempts: u32) -> Route {
        Route {
            event: event.into(),
            handler: format!("{event}:{completion}"),
            completion,
            max_attempts: attempts,
        }
    }

    fn test_clock() -> (Clock, clock::ClockControl) {
        Clock::manual(chrono::DateTime::UNIX_EPOCH)
    }

    fn in_mem_store(clock: Clock) -> Result<Store, Error> {
        sqlite_store_from_connection(Connection::open_in_memory()?, clock)
    }

    async fn claim(store: &Store) -> Result<Claim, Error> {
        store
            .backend()
            .claim("original")
            .await?
            .ok_or_else(|| invariant("expected ready delivery"))
    }

    #[tokio::test]
    async fn sqlite_only_original_deployment_recovers_and_old_owner_cannot_write(
    ) -> Result<(), Error> {
        let (clock, control) = test_clock();
        let store = in_mem_store(clock)?;
        let backend = store.backend();
        backend
            .register("original", &[route("root", false, 2)])
            .await?;
        backend
            .register("replacement", &[route("root", false, 2)])
            .await?;
        let key = Key::new();
        backend.admit("original", key, "root", json!({})).await?;
        let old = claim(&store).await?;
        control.advance(Duration::from_secs(31));
        assert!(backend.claim("replacement").await?.is_none());
        assert_eq!(backend.status(key).await?, Status::Running);
        let resumed = claim(&store).await?;
        assert_eq!(old.delivery, resumed.delivery);
        assert_ne!(old.token, resumed.token);
        assert!(matches!(
            backend.emit(&old, 0, "child", json!({})).await,
            Err(Error::LostOwnership)
        ));
        backend.finish(&resumed, Ok(()), 0).await?;
        assert_eq!(
            backend.status(key).await?,
            Status::Settled(Outcome::Succeeded)
        );
        let history = backend.history(key, 0, 1).await?;
        assert!(matches!(
            history.attempts.first().map(|a| &a.outcome),
            Some(AttemptOutcome::Interrupted)
        ));
        let second = backend
            .history(
                key,
                history
                    .next
                    .ok_or_else(|| invariant("missing page cursor"))?,
                1,
            )
            .await?;
        assert!(matches!(
            second.attempts.first().map(|a| &a.outcome),
            Some(AttemptOutcome::Succeeded)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_failed_parent_waits_for_children_and_work_emitted_by_finalizers(
    ) -> Result<(), Error> {
        let (clock, _) = test_clock();
        let store = in_mem_store(clock)?;
        let backend = store.backend();
        backend
            .register(
                "original",
                &[
                    route("root", false, 1),
                    route("root", true, 1),
                    route("child", true, 1),
                    route("tail", false, 1),
                ],
            )
            .await?;
        let key = Key::new();
        backend.admit("original", key, "root", json!({})).await?;
        let parent = claim(&store).await?;
        backend.emit(&parent, 0, "child", json!({})).await?;
        backend
            .finish(
                &parent,
                Err(Failure::permanent("parent failed after acceptance")),
                1,
            )
            .await?;
        assert_eq!(backend.status(key).await?, Status::Running);
        let child_finalizer = claim(&store).await?;
        assert!(child_finalizer.completion);
        backend.emit(&child_finalizer, 0, "tail", json!({})).await?;
        backend.finish(&child_finalizer, Ok(()), 1).await?;
        assert_eq!(backend.status(key).await?, Status::Running);
        let tail = claim(&store).await?;
        backend.finish(&tail, Ok(()), 0).await?;
        let root_finalizer = claim(&store).await?;
        assert_eq!(root_finalizer.event, "root");
        assert_eq!(root_finalizer.prerequisite, Outcome::Failed);
        backend.emit(&root_finalizer, 0, "tail", json!({})).await?;
        backend.finish(&root_finalizer, Ok(()), 1).await?;
        assert_eq!(backend.status(key).await?, Status::Running);
        let final_tail = claim(&store).await?;
        backend.finish(&final_tail, Ok(()), 0).await?;
        assert_eq!(backend.status(key).await?, Status::Settled(Outcome::Failed));
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_successful_return_cannot_skip_saved_journal_entries() -> Result<(), Error> {
        let (clock, _) = test_clock();
        let store = in_mem_store(clock)?;
        let backend = store.backend();
        backend
            .register("original", &[route("root", false, 2)])
            .await?;
        let key = Key::new();
        backend.admit("original", key, "root", json!({})).await?;
        let first = claim(&store).await?;
        backend.save(&first, 0, json!(42)).await?;
        backend
            .finish(&first, Err(Failure::retryable("after save")), 1)
            .await?;
        let second = claim(&store).await?;
        backend.finish(&second, Ok(()), 0).await?;
        assert_eq!(backend.status(key).await?, Status::Settled(Outcome::Failed));
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_root_key_is_idempotent_and_rejects_conflict() -> Result<(), Error> {
        let (clock, _) = test_clock();
        let store = in_mem_store(clock)?;
        let backend = store.backend();
        backend
            .register("v1", &[route("commit", false, 1)])
            .await?;
        let key = Key::new();
        let first = backend
            .admit("v1", key, "commit", json!({"to": "a@example.com"}))
            .await?;
        let replay = backend
            .admit("v1", key, "commit", json!({"to": "a@example.com"}))
            .await?;
        assert_eq!(first, replay);
        assert!(matches!(
            backend
                .admit("v1", key, "commit", json!({"to": "b@example.com"}))
                .await,
            Err(Error::Conflict)
        ));
        Ok(())
    }

    #[derive(Clone, Serialize, Deserialize)]
    struct SendStep {
        id: u32,
    }
    impl Event for SendStep {
        const NAME: &'static str = "test.send_step";
    }

    #[derive(Clone, Serialize, Deserialize)]
    struct ReceiptLogged {
        receipt: String,
    }
    impl Event for ReceiptLogged {
        const NAME: &'static str = "test.receipt_logged";
    }

    struct RestartDeps {
        external_calls: Arc<AtomicUsize>,
        fail_once: Arc<AtomicUsize>,
        logged: Arc<AtomicUsize>,
        settled_calls: Arc<AtomicUsize>,
    }

    #[crate::handler(max_attempts = 2)]
    async fn send_once(ev: Arc<SendStep>, mut ctx: Ctx<RestartDeps>) -> Result<(), Failure> {
        let deps = ctx.deps.clone();
        let receipt = ctx
            .run(|| async {
                let n = deps.external_calls.fetch_add(1, Ordering::SeqCst);
                Ok(format!("rcpt-{}-{n}", ev.id))
            })
            .await?;
        if deps
            .fail_once
            .compare_exchange(1, 0, Ordering::SeqCst, Ordering::SeqCst)
            .is_ok()
        {
            return Err(Failure::retryable("simulated crash after external send"));
        }
        ctx.emit(ReceiptLogged { receipt }).await?;
        Ok(())
    }

    #[crate::handler]
    async fn log_receipt(_ev: Arc<ReceiptLogged>, ctx: Ctx<RestartDeps>) -> Result<(), Failure> {
        ctx.deps.logged.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    #[crate::handler]
    async fn on_settled(ev: Settled<SendStep>, ctx: Ctx<RestartDeps>) -> Result<(), Failure> {
        assert_eq!(ev.outcome, Outcome::Succeeded);
        ctx.deps.settled_calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    #[tokio::test]
    async fn sqlite_file_replays_journal_across_reopen_without_duplicate_side_effect(
    ) -> Result<(), Error> {
        let dir = tempfile::tempdir().map_err(|e| Error::Storage(e.to_string()))?;
        let db_path = dir.path().join("durable.sqlite");
        let key = Key::new();

        let external_calls = Arc::new(AtomicUsize::new(0));
        let fail_once = Arc::new(AtomicUsize::new(1));
        let logged = Arc::new(AtomicUsize::new(0));
        let settled_calls = Arc::new(AtomicUsize::new(0));

        let deps = RestartDeps {
            external_calls: Arc::clone(&external_calls),
            fail_once: Arc::clone(&fail_once),
            logged: Arc::clone(&logged),
            settled_calls: Arc::clone(&settled_calls),
        };
        {
            let store = sqlite_store(&db_path, Clock::real())?;
            let engine = durable(store, deps)
                .deployment("v1")
                .concurrency(1)
                .handle(send_once)
                .handle(log_receipt)
                .handle(on_settled)
                .start()
                .await?;
            engine.emit_with_key(SendStep { id: 7 }, key).await?;
            assert_eq!(engine.after(key).await?, Outcome::Succeeded);
            assert_eq!(external_calls.load(Ordering::SeqCst), 1);
            assert_eq!(logged.load(Ordering::SeqCst), 1);
            assert_eq!(settled_calls.load(Ordering::SeqCst), 1);
            let hist = engine.history(key, 0, 10).await?;
            assert!(hist.attempts.len() >= 3);
            let _ = engine.stop_and_wait(Duration::from_secs(2)).await;
        }

        // Reopen exact same SQLite file from disk and confirm settled state & history survived.
        let store2 = sqlite_store(&db_path, Clock::real())?;
        assert_eq!(
            store2.backend().status(key).await?,
            Status::Settled(Outcome::Succeeded)
        );
        let hist2 = store2.backend().history(key, 0, 10).await?;
        assert!(hist2.attempts.len() >= 3);
        Ok(())
    }

    #[test]
    fn next_queue_order_uses_covering_index_for_o1_max_lookup() -> Result<(), Error> {
        let conn = Connection::open_in_memory()?;
        migrate_sqlite(&conn)?;
        let mut stmt = conn.prepare(
            "EXPLAIN QUERY PLAN SELECT COALESCE(MAX(queue_order), 0) FROM durable_delivery",
        )?;
        let plans: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(3))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(
            plans
                .iter()
                .any(|line| line.contains("durable_delivery_queue_order_all")),
            "expected O(1) covering index lookup on durable_delivery_queue_order_all, got plan: {plans:?}"
        );
        Ok(())
    }

    async fn assert_retry_after_backoff(
        store: Store,
        handle: &clock::ClockControl,
    ) -> Result<(), Error> {
        let backend = store.backend();
        let route = Route {
            event: "work".to_owned(),
            handler: "handle_work".to_owned(),
            completion: false,
            max_attempts: 3,
        };
        backend.register("v1", &[route]).await?;

        let k1 = Key::new();
        let k2 = Key::new();
        backend
            .admit("v1", k1, "work", serde_json::json!({"id": 1}))
            .await?;
        backend
            .admit("v1", k2, "work", serde_json::json!({"id": 2}))
            .await?;

        // Claim k1 and fail with RetryAfter(5s): k1 must not be re-claimed until clock advances 5s,
        // while k2 remains immediately claimable (worker slot yielded).
        let c1 = backend
            .claim("v1")
            .await?
            .ok_or_else(|| Error::Invariant("expected claim for k1".into()))?;
        assert_eq!(c1.payload.get("id").and_then(Value::as_i64), Some(1));
        backend
            .finish(&c1, Err(Failure::retry_after(Duration::from_secs(5), "busy")), 0)
            .await?;

        let c2 = backend
            .claim("v1")
            .await?
            .ok_or_else(|| Error::Invariant("expected claim for k2 while k1 backs off".into()))?;
        assert_eq!(c2.payload.get("id").and_then(Value::as_i64), Some(2));
        backend.finish(&c2, Ok(()), 0).await?;

        assert!(
            backend.claim("v1").await?.is_none(),
            "k1 must stay unclaimable before backoff elapses"
        );
        handle.advance(Duration::from_secs(4));
        assert!(
            backend.claim("v1").await?.is_none(),
            "k1 must still stay unclaimable at 4s < 5s"
        );
        handle.advance(Duration::from_secs(1));
        let c1_retry = backend
            .claim("v1")
            .await?
            .ok_or_else(|| Error::Invariant("expected k1 claimable once 5s elapses".into()))?;
        assert_eq!(c1_retry.payload.get("id").and_then(Value::as_i64), Some(1));
        backend.finish(&c1_retry, Ok(()), 0).await?;
        assert_eq!(backend.status(k1).await?, Status::Settled(Outcome::Succeeded));
        assert_eq!(backend.status(k2).await?, Status::Settled(Outcome::Succeeded));
        Ok(())
    }

    #[tokio::test]
    async fn retry_after_defers_claim_and_yields_slot_in_memory_and_sqlite() -> Result<(), Error> {
        let (mem_clock, mem_handle) = Clock::manual(clock::Time::UNIX_EPOCH);
        assert_retry_after_backoff(crate::memory_store(mem_clock), &mem_handle).await?;

        let (sql_clock, sql_handle) = Clock::manual(clock::Time::UNIX_EPOCH);
        let sql_store = sqlite_store_from_connection(Connection::open_in_memory()?, sql_clock)?;
        assert_retry_after_backoff(sql_store, &sql_handle).await?;
        Ok(())
    }

    #[test]
    fn migrate_sqlite_adds_available_at_ms_to_existing_table() -> Result<(), Error> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE durable_delivery (
                id TEXT PRIMARY KEY,
                queue_order INTEGER NOT NULL,
                event TEXT NOT NULL,
                handler TEXT NOT NULL,
                completion INTEGER NOT NULL,
                max_attempts INTEGER NOT NULL,
                attempts INTEGER NOT NULL DEFAULT 0,
                state TEXT NOT NULL,
                token TEXT,
                lease_until_ms INTEGER,
                failure TEXT,
                children INTEGER NOT NULL DEFAULT 0,
                child_failed INTEGER NOT NULL DEFAULT 0,
                body_failed INTEGER NOT NULL DEFAULT 0,
                journal_length INTEGER NOT NULL DEFAULT 0
            );",
        )?;
        migrate_sqlite(&conn)?;
        // Second call must stay idempotent.
        migrate_sqlite(&conn)?;
        let cols: Vec<String> = conn
            .prepare("PRAGMA table_info(durable_delivery)")?
            .query_map([], |r| r.get::<_, String>(1))?
            .collect::<Result<Vec<_>, _>>()?;
        assert!(cols.iter().any(|c| c == "available_at_ms"));
        Ok(())
    }
}
