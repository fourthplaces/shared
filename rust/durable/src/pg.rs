use crate::{
    context::Execution, engine::Engine, journal::Entry, store::*, Error, Event, EventId, Failure,
    Key, Outcome, Receipt, Status,
};
use async_trait::async_trait;
use serde_json::Value;
use sqlx::{types::Json, PgPool, Postgres as Pg, Row, Transaction};
use std::sync::Arc;
use uuid::Uuid;

pub fn pg_store(pool: PgPool) -> Store {
    Store {
        inner: StoreInner::Postgres(Arc::new(Postgres { pool })),
    }
}
/// Creates Durable's tables. Safe to repeat. A running engine never creates them: starting one on a
/// database that has not been migrated fails, with the database's own words.
pub async fn migrate(pool: &PgPool) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    sqlx::Executor::execute(&mut *tx, include_str!("../migrations/0001_baseline.sql")).await?;
    sqlx::Executor::execute(&mut *tx, include_str!("../migrations/0002_available_at.sql")).await?;
    tx.commit().await?;
    Ok(())
}
pub(crate) struct Postgres {
    pool: PgPool,
}

#[derive(sqlx::Type, PartialEq, Eq)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
enum State {
    Waiting,
    Ready,
    Running,
    BodyDone,
    Finished,
}

const ROOT_INSERT: &str = "INSERT INTO durable.root(key,event,event_name,payload) VALUES($1,$2,$3,$4) ON CONFLICT(key) DO NOTHING RETURNING event";
const ROOT_READ: &str = "SELECT event,event_name,payload FROM durable.root WHERE key=$1";
const ROUTES: &str = "SELECT routes FROM durable.deployment WHERE id=$1";
const EVENT_INSERT: &str = "INSERT INTO durable.event(id,root_key,deployment,name,payload,parent,ordinary_pending,completion_pending) VALUES($1,$2,$3,$4,$5,$6,$7,$8)";
const DELIVERY_INSERT: &str = "INSERT INTO durable.delivery(id,event,handler,completion,max_attempts,state) VALUES($1,$2,$3,$4,$5,$6)";
const CURRENT: &str = "SELECT d.event,d.token,d.state,d.lease_until,d.failure,d.journal_length,d.attempts,d.max_attempts,e.root_key,e.deployment FROM durable.delivery d JOIN durable.event e ON e.id=d.event WHERE d.id=$1 FOR UPDATE OF d";
// Takeovers, poison and finish lock the row FOR UPDATE. A domain transaction must
// exclude those, but must allow concurrent purchases and renewal of lease_until.
const CHECK_AUTHORITY: &str =
    "SELECT token,state,lease_until,failure FROM durable.delivery WHERE id=$1 FOR KEY SHARE";

const CLAIM: &str = "SELECT d.id,d.event,d.handler,d.completion,d.attempts,d.max_attempts,d.state,d.token,d.failure,e.name,e.payload,e.root_key,e.prerequisite_failed FROM durable.delivery d JOIN durable.event e ON e.id=d.event WHERE e.deployment=$1 AND ((d.state='ready' AND (d.available_at IS NULL OR d.available_at<=clock_timestamp())) OR (d.state='running' AND d.lease_until<=clock_timestamp())) ORDER BY d.queue_order FOR UPDATE OF d SKIP LOCKED LIMIT 1";
const EVENT_LOCK: &str = "SELECT parent,ordinary_pending,completion_pending,prerequisite_failed,failed,settled FROM durable.event WHERE id=$1 FOR UPDATE";
const DELIVERY_FINISH: &str = "UPDATE durable.delivery SET state='finished' WHERE id=$1 AND state='body_done' AND children=0 RETURNING event,completion,(body_failed OR child_failed) AS failed";
const EVENT_DECREMENT: &str = "UPDATE durable.event SET ordinary_pending=ordinary_pending-CASE WHEN $2 THEN 0 ELSE 1 END,completion_pending=completion_pending-CASE WHEN $2 THEN 1 ELSE 0 END,failed=failed OR $3 WHERE id=$1";
const JOURNAL_READ: &str = "SELECT value FROM durable.journal WHERE delivery=$1 AND position=$2";
const JOURNAL_INSERT: &str =
    "INSERT INTO durable.journal(delivery,position,value) VALUES($1,$2,$3)";
const FRESH_DELIVERY: &str = "SELECT d.id,d.event,d.handler,d.completion,d.attempts,d.max_attempts,d.state,d.token,d.failure,e.name,e.payload,e.root_key,e.prerequisite_failed FROM durable.delivery d JOIN durable.event e ON e.id=d.event WHERE d.event=$1 AND d.completion=false FOR UPDATE OF d";

fn integer(value: u64) -> Result<i64, Error> {
    i64::try_from(value).map_err(|error| {
        Error::Setting(format!(
            "journal position exceeds PostgreSQL bigint: {error}"
        ))
    })
}
fn invariant(message: &str) -> Error {
    Error::Invariant(message.into())
}
fn failure(value: Option<Value>) -> Result<Option<Failure>, Error> {
    value
        .map(serde_json::from_value)
        .transpose()
        .map_err(Error::from)
}
async fn try_insert_root(
    tx: &mut Transaction<'_, Pg>,
    build: &str,
    key: Key,
    name: &str,
    payload: &Value,
) -> Result<Option<Uuid>, Error> {
    let id = Uuid::new_v4();
    let inserted: Option<Uuid> = sqlx::query_scalar(ROOT_INSERT)
        .bind(key.as_uuid())
        .bind(id)
        .bind(name)
        .bind(Json(payload))
        .fetch_optional(&mut **tx)
        .await?;
    if inserted.is_some() {
        add_event(tx, build, key, id, name, payload, None).await?;
        Ok(Some(id))
    } else {
        Ok(None)
    }
}

enum Access {
    Authority,
    Journal,
    EndAttempt,
}

async fn current(
    tx: &mut Transaction<'_, Pg>,
    claim: &Claim,
    access: Access,
) -> Result<sqlx::postgres::PgRow, Error> {
    let select = match access {
        Access::Authority => CHECK_AUTHORITY,
        Access::Journal | Access::EndAttempt => CURRENT,
    };
    let row = sqlx::query(select)
        .bind(claim.delivery)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or(Error::LostOwnership)?;
    // Read server time after acquiring the row lock, not before a potentially long wait.
    let now: chrono::DateTime<chrono::Utc> = sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(&mut **tx)
        .await?;
    let token: Option<Uuid> = row.try_get("token")?;
    let until: Option<chrono::DateTime<chrono::Utc>> = row.try_get("lease_until")?;
    let state: State = row.try_get("state")?;
    if state != State::Running
        || token != Some(claim.token)
        || until.is_none_or(|at| at <= now)
    {
        return Err(Error::LostOwnership);
    }
    if !matches!(access, Access::EndAttempt)
        && row.try_get::<Option<Value>, _>("failure")?.is_some()
    {
        return Err(Error::LostOwnership);
    }
    Ok(row)
}
async fn finish_delivery(tx: &mut Transaction<'_, Pg>, id: Uuid) -> Result<Option<Uuid>, Error> {
    let Some(row) = sqlx::query(DELIVERY_FINISH)
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
    else {
        return Ok(None);
    };
    let event: Uuid = row.try_get("event")?;
    sqlx::query(EVENT_DECREMENT)
        .bind(event)
        .bind(row.try_get::<bool, _>("completion")?)
        .bind(row.try_get::<bool, _>("failed")?)
        .execute(&mut **tx)
        .await?;
    Ok(Some(event))
}
async fn propagate(tx: &mut Transaction<'_, Pg>, mut id: Uuid) -> Result<(), Error> {
    loop {
        let row = sqlx::query(EVENT_LOCK)
            .bind(id)
            .fetch_one(&mut **tx)
            .await?;
        let ordinary: i64 = row.try_get("ordinary_pending")?;
        let completion: i64 = row.try_get("completion_pending")?;
        let failed: bool = row.try_get("failed")?;
        if ordinary == 0
            && row
                .try_get::<Option<bool>, _>("prerequisite_failed")?
                .is_none()
        {
            sqlx::query("UPDATE durable.event SET prerequisite_failed=failed WHERE id=$1")
                .bind(id)
                .execute(&mut **tx)
                .await?;
            sqlx::query(
                "UPDATE durable.delivery SET state='ready' WHERE event=$1 AND state='waiting'",
            )
            .bind(id)
            .execute(&mut **tx)
            .await?;
        }
        if row.try_get::<bool, _>("settled")? || ordinary != 0 || completion != 0 {
            return Ok(());
        }
        sqlx::query("UPDATE durable.event SET settled=true WHERE id=$1")
            .bind(id)
            .execute(&mut **tx)
            .await?;
        let Some(parent) = row.try_get::<Option<Uuid>, _>("parent")? else {
            return Ok(());
        };
        sqlx::query("UPDATE durable.delivery SET children=children-1,child_failed=child_failed OR $2 WHERE id=$1")
            .bind(parent).bind(failed).execute(&mut **tx).await?;
        match finish_delivery(tx, parent).await? {
            Some(next) => id = next,
            None => return Ok(()),
        }
    }
}
async fn add_event(
    tx: &mut Transaction<'_, Pg>,
    build: &str,
    key: Key,
    id: Uuid,
    name: &str,
    payload: &Value,
    parent: Option<Uuid>,
) -> Result<(), Error> {
    let encoded: Value = sqlx::query_scalar(ROUTES)
        .bind(build)
        .fetch_one(&mut **tx)
        .await?;
    let all: Vec<Route> = serde_json::from_value(encoded)?;
    let routes: Vec<_> = all.into_iter().filter(|r| r.event == name).collect();
    let ordinary = routes.iter().filter(|r| !r.completion).count() as i64;
    let completion = routes.iter().filter(|r| r.completion).count() as i64;
    sqlx::query(EVENT_INSERT)
        .bind(id)
        .bind(key.as_uuid())
        .bind(build)
        .bind(name)
        .bind(Json(payload))
        .bind(parent)
        .bind(ordinary)
        .bind(completion)
        .execute(&mut **tx)
        .await?;
    for route in routes {
        sqlx::query(DELIVERY_INSERT)
            .bind(Uuid::new_v4())
            .bind(id)
            .bind(route.handler)
            .bind(route.completion)
            .bind(i64::from(route.max_attempts))
            .bind(if route.completion { "waiting" } else { "ready" })
            .execute(&mut **tx)
            .await?;
    }
    propagate(tx, id).await
}
async fn admit_in(
    tx: &mut Transaction<'_, Pg>,
    build: &str,
    key: Key,
    name: &str,
    payload: Value,
) -> Result<Receipt, Error> {
    if let Some(id) = try_insert_root(tx, build, key, name, &payload).await? {
        return Ok(receipt(key, id));
    }
    let row = sqlx::query(ROOT_READ)
        .bind(key.as_uuid())
        .fetch_one(&mut **tx)
        .await?;
    if row.try_get::<String, _>("event_name")? != name
        || row.try_get::<Value, _>("payload")? != payload
    {
        return Err(Error::Conflict);
    }
    Ok(receipt(key, row.try_get("event")?))
}
async fn entry(
    tx: &mut Transaction<'_, Pg>,
    claim: &Claim,
    position: u64,
) -> Result<Option<Entry>, Error> {
    let value: Option<Value> = sqlx::query_scalar(JOURNAL_READ)
        .bind(claim.delivery)
        .bind(integer(position)?)
        .fetch_optional(&mut **tx)
        .await?;
    value
        .map(serde_json::from_value)
        .transpose()
        .map_err(Error::from)
}
async fn append(
    tx: &mut Transaction<'_, Pg>,
    claim: &Claim,
    position: u64,
    value: Entry,
) -> Result<(), Error> {
    sqlx::query(JOURNAL_INSERT)
        .bind(claim.delivery)
        .bind(integer(position)?)
        .bind(Json(value))
        .execute(&mut **tx)
        .await?;
    sqlx::query("UPDATE durable.delivery SET journal_length=journal_length+1 WHERE id=$1")
        .bind(claim.delivery)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
async fn end_attempt(
    tx: &mut Transaction<'_, Pg>,
    token: Uuid,
    outcome: AttemptOutcome,
) -> Result<(), Error> {
    sqlx::query("UPDATE durable.attempt SET outcome=$2,ended_at=clock_timestamp() WHERE token=$1")
        .bind(token)
        .bind(Json(outcome))
        .execute(&mut **tx)
        .await?;
    Ok(())
}

// Leases a delivery row and builds the Claim. Shared between the queue-pop path and the
// fresh-root-from-source path; both end here after any cleanup.
async fn lease_delivery(
    tx: &mut Transaction<'_, Pg>,
    row: &sqlx::postgres::PgRow,
) -> Result<Claim, Error> {
    let id: Uuid = row.try_get("id")?;
    let root_key: Uuid = row.try_get("root_key")?;
    let handler: String = row.try_get("handler")?;
    let event_name: String = row.try_get("name")?;
    let payload: Value = row.try_get("payload")?;
    let completion: bool = row.try_get("completion")?;
    let prerequisite_failed: Option<bool> = row.try_get("prerequisite_failed")?;
    let attempts: i64 = row.try_get("attempts")?;
    let token = Uuid::new_v4();
    let prerequisite = if completion {
        Outcome::from_failed(
            prerequisite_failed
                .ok_or_else(|| invariant("completion claimed before prerequisite"))?,
        )
    } else {
        Outcome::Succeeded
    };
    sqlx::query("UPDATE durable.delivery SET state='running',token=$2,lease_until=clock_timestamp()+make_interval(secs=>$3),available_at=NULL,attempts=attempts+1,failure=NULL WHERE id=$1")
        .bind(id).bind(token).bind(LEASE_SECONDS as f64).execute(&mut **tx).await?;
    sqlx::query("INSERT INTO durable.attempt(delivery,root_key,token,number,outcome) VALUES($1,$2,$3,$4,$5)")
        .bind(id).bind(root_key).bind(token).bind(attempts + 1).bind(Json(AttemptOutcome::Running)).execute(&mut **tx).await?;
    Ok(Claim {
        delivery: id,
        token,
        handler,
        event: event_name,
        payload,
        completion,
        prerequisite,
    })
}

async fn source_claim(
    tx: &mut Transaction<'_, Pg>,
    build: &str,
    source: &dyn crate::engine::ErasedSource,
) -> Result<Option<Claim>, Error> {
    let Some((key, name, payload)) = source.take(tx, build).await? else {
        return Ok(None);
    };
    let event_id = try_insert_root(tx, build, key, name, &payload)
        .await?
        .ok_or_else(|| invariant("source provided a key that already has a root"))?;
    let row = sqlx::query(FRESH_DELIVERY)
        .bind(event_id)
        .fetch_one(&mut **tx)
        .await?;
    Ok(Some(lease_delivery(tx, &row).await?))
}

// Single claim routine: tries the queue first; if empty and a source gate is given, pulls a
// fresh root from the source in a new transaction and claims its ordinary delivery there.
async fn claim_work(
    pool: &PgPool,
    build: &str,
    gate: Option<&crate::engine::SourceGate>,
) -> Result<Option<Claim>, Error> {
    let mut tx = pool.begin().await?;
    if let Some(row) = sqlx::query(CLAIM)
        .bind(build)
        .fetch_optional(&mut *tx)
        .await?
    {
        let id: Uuid = row.try_get("id")?;
        let attempts: i64 = row.try_get("attempts")?;
        let max_attempts: i64 = row.try_get("max_attempts")?;
        if row.try_get::<State, _>("state")? == State::Running {
            let previous: Uuid = row.try_get("token")?;
            let failed = failure(row.try_get("failure")?)?;
            end_attempt(
                &mut tx,
                previous,
                failed
                    .clone()
                    .map(AttemptOutcome::Failed)
                    .unwrap_or(AttemptOutcome::Interrupted),
            )
            .await?;
            if attempts >= max_attempts
                || failed.as_ref().is_some_and(|f| !f.class.is_retryable())
            {
                sqlx::query("UPDATE durable.delivery SET state='body_done',body_failed=true,token=NULL,lease_until=NULL,available_at=NULL WHERE id=$1")
                    .bind(id).execute(&mut *tx).await?;
                if let Some(event) = finish_delivery(&mut tx, id).await? {
                    propagate(&mut tx, event).await?;
                }
                tx.commit().await?;
                return Ok(None);
            }
            if let Some(delay) = failed
                .as_ref()
                .and_then(|f| f.class.retry_delay())
                .filter(|d| !d.is_zero())
            {
                sqlx::query("UPDATE durable.delivery SET state='ready',token=NULL,lease_until=NULL,failure=NULL,available_at=clock_timestamp()+make_interval(secs=>$2) WHERE id=$1")
                    .bind(id).bind(delay.as_secs_f64()).execute(&mut *tx).await?;
                tx.commit().await?;
                return Ok(None);
            }
        }
        let claim = lease_delivery(&mut tx, &row).await?;
        tx.commit().await?;
        return Ok(Some(claim));
    }
    // Queue empty — commit the read-only probe so we release any transient SKIP LOCKED scan lock
    // (a row that changed during the scan is locked, rechecked, and excluded) without inflating
    // pg_stat_database.xact_rollback, and so the source never inherits a delivery lock.
    tx.commit().await?;
    let Some(gate) = gate else {
        return Ok(None);
    };
    // Fast-path check before acquiring a second connection (do not hold the gate read lock across
    // pool.begin(), or a saturated pool could delay shutdown's gate.write()).
    if gate.read().await.is_none() {
        return Ok(None);
    }
    let mut tx = pool.begin().await?;
    let guard = gate.read().await;
    let Some(source) = guard.as_deref() else {
        tx.commit().await?;
        return Ok(None);
    };
    let result = source_claim(&mut tx, build, source).await;
    match result {
        Ok(Some(claim)) => {
            tx.commit().await?;
            Ok(Some(claim))
        }
        Ok(None) => {
            // Only roll back if the source actually wrote to the transaction (assigned an XID) or
            // left the transaction aborted (`25P02`); read-only idle probes commit cleanly so they
            // do not drive xact_rollback storms.
            match sqlx::query_scalar::<_, bool>("SELECT pg_current_xact_id_if_assigned() IS NOT NULL")
                .fetch_one(&mut *tx)
                .await
            {
                Ok(false) => tx.commit().await?,
                Ok(true) | Err(_) => tx.rollback().await?,
            }
            Ok(None)
        }
        Err(e) => {
            tx.rollback().await?;
            Err(e)
        }
    }
}

#[async_trait]
impl Backend for Postgres {
    async fn register(&self, build: &str, routes: &[Route]) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        sqlx::query(
            "INSERT INTO durable.deployment(id,routes) VALUES($1,$2) ON CONFLICT(id) DO NOTHING",
        )
        .bind(build)
        .bind(Json(routes))
        .execute(&mut *tx)
        .await?;
        let saved: Value = sqlx::query_scalar(ROUTES)
            .bind(build)
            .fetch_one(&mut *tx)
            .await?;
        if saved != serde_json::to_value(routes)? {
            return Err(Error::Registration(
                "deployment has different registrations".into(),
            ));
        }
        tx.commit().await?;
        Ok(())
    }
    async fn admit(
        &self,
        build: &str,
        key: Key,
        name: &str,
        payload: Value,
    ) -> Result<Receipt, Error> {
        let mut tx = self.pool.begin().await?;
        let result = admit_in(&mut tx, build, key, name, payload).await?;
        tx.commit().await?;
        Ok(result)
    }
    async fn claim(&self, build: &str) -> Result<Option<Claim>, Error> {
        claim_work(&self.pool, build, None).await
    }
    async fn renew(&self, claim: &Claim) -> Result<(), Error> {
        let result=sqlx::query("UPDATE durable.delivery SET lease_until=clock_timestamp()+make_interval(secs=>$3) WHERE id=$1 AND token=$2 AND state='running' AND lease_until>clock_timestamp()")
            .bind(claim.delivery).bind(claim.token).bind(LEASE_SECONDS as f64).execute(&self.pool).await?;
        if result.rows_affected() != 1 {
            return Err(Error::LostOwnership);
        }
        Ok(())
    }
    async fn read(&self, claim: &Claim, position: u64) -> Result<Option<Entry>, Error> {
        let mut tx = self.pool.begin().await?;
        let row = current(&mut tx, claim, Access::Journal).await?;
        if integer(position)? > row.try_get::<i64, _>("journal_length")? {
            return Err(Error::ReplayMismatch);
        }
        let value = entry(&mut tx, claim, position).await?;
        tx.commit().await?;
        Ok(value)
    }
    async fn save(&self, claim: &Claim, position: u64, value: Value) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        let row = current(&mut tx, claim, Access::Journal).await?;
        if integer(position)? != row.try_get::<i64, _>("journal_length")? {
            return Err(Error::ReplayMismatch);
        }
        append(&mut tx, claim, position, Entry::Returned(value)).await?;
        tx.commit().await?;
        Ok(())
    }
    async fn emit(
        &self,
        claim: &Claim,
        position: u64,
        name: &str,
        payload: Value,
    ) -> Result<Receipt, Error> {
        let mut tx = self.pool.begin().await?;
        let row = current(&mut tx, claim, Access::Journal).await?;
        if let Some(value) = entry(&mut tx, claim, position).await? {
            let Entry::Emitted(id) = value else {
                return Err(Error::ReplayMismatch);
            };
            let event = sqlx::query("SELECT root_key,name,payload FROM durable.event WHERE id=$1")
                .bind(id.0)
                .fetch_one(&mut *tx)
                .await?;
            if event.try_get::<String, _>("name")? != name
                || event.try_get::<Value, _>("payload")? != payload
            {
                return Err(Error::ReplayMismatch);
            }
            let receipt = receipt(Key::from_uuid(event.try_get("root_key")?), id.0);
            tx.commit().await?;
            return Ok(receipt);
        }
        if integer(position)? != row.try_get::<i64, _>("journal_length")? {
            return Err(Error::ReplayMismatch);
        }
        let key = Key::from_uuid(row.try_get("root_key")?);
        let build: String = row.try_get("deployment")?;
        let id = Uuid::new_v4();
        sqlx::query("UPDATE durable.delivery SET children=children+1 WHERE id=$1")
            .bind(claim.delivery)
            .execute(&mut *tx)
            .await?;
        append(&mut tx, claim, position, Entry::Emitted(EventId(id))).await?;
        add_event(
            &mut tx,
            &build,
            key,
            id,
            name,
            &payload,
            Some(claim.delivery),
        )
        .await?;
        tx.commit().await?;
        Ok(receipt(key, id))
    }
    async fn poison(&self, claim: &Claim, failed: &Failure) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        let row = current(&mut tx, claim, Access::EndAttempt).await?;
        let failed = failure(row.try_get("failure")?)?.unwrap_or_else(|| failed.clone());
        sqlx::query("UPDATE durable.delivery SET failure=$2 WHERE id=$1")
            .bind(claim.delivery)
            .bind(Json(&failed))
            .execute(&mut *tx)
            .await?;
        sqlx::query("UPDATE durable.attempt SET outcome=$2 WHERE token=$1")
            .bind(claim.token)
            .bind(Json(AttemptOutcome::Failed(failed)))
            .execute(&mut *tx)
            .await?;
        tx.commit().await?;
        Ok(())
    }
    async fn finish(
        &self,
        claim: &Claim,
        result: Result<(), Failure>,
        position: u64,
    ) -> Result<(), Error> {
        let mut tx = self.pool.begin().await?;
        let row = current(&mut tx, claim, Access::EndAttempt).await?;
        let result = if let Some(failed) = failure(row.try_get("failure")?)? {
            Err(failed)
        } else if result.is_ok() && integer(position)? != row.try_get::<i64, _>("journal_length")? {
            Err(Failure::permanent(Error::ReplayMismatch))
        } else {
            result
        };
        end_attempt(
            &mut tx,
            claim.token,
            match &result {
                Ok(()) => AttemptOutcome::Succeeded,
                Err(f) => AttemptOutcome::Failed(f.clone()),
            },
        )
        .await?;
        let attempts = row.try_get::<i64, _>("attempts")?;
        let max_attempts = row.try_get::<i64, _>("max_attempts")?;
        let retry_delay = if attempts < max_attempts {
            result.as_ref().err().and_then(|f| f.class.retry_delay())
        } else {
            None
        };
        let retry = retry_delay.is_some();
        let delay_secs = retry_delay.map_or(0.0, |d| d.as_secs_f64());
        sqlx::query(
            "UPDATE durable.delivery SET state=$2,token=NULL,lease_until=NULL,failure=NULL,body_failed=$3,\
             available_at=CASE WHEN $4 > 0 THEN clock_timestamp()+make_interval(secs=>$4) ELSE NULL END \
             WHERE id=$1",
        )
        .bind(claim.delivery)
        .bind(if retry { "ready" } else { "body_done" })
        .bind(result.is_err())
        .bind(delay_secs)
        .execute(&mut *tx)
        .await?;
        if !retry {
            if let Some(event) = finish_delivery(&mut tx, claim.delivery).await? {
                propagate(&mut tx, event).await?;
            }
        }
        tx.commit().await?;
        Ok(())
    }
    async fn status(&self, key: Key) -> Result<Status, Error> {
        let row=sqlx::query("SELECT e.settled,e.failed FROM durable.root r JOIN durable.event e ON e.id=r.event WHERE r.key=$1")
            .bind(key.as_uuid()).fetch_optional(&self.pool).await?.ok_or(Error::UnknownKey)?;
        Ok(if row.try_get("settled")? {
            Status::Settled(Outcome::from_failed(row.try_get("failed")?))
        } else {
            Status::Running
        })
    }
    async fn history(&self, key: Key, after: u64, limit: u32) -> Result<HistoryPage, Error> {
        check_page(limit)?;
        self.status(key).await?;
        let rows=sqlx::query("SELECT a.sequence,a.delivery,a.number,a.outcome,d.handler FROM durable.attempt a JOIN durable.delivery d ON d.id=a.delivery WHERE a.root_key=$1 AND a.sequence>$2 ORDER BY a.sequence LIMIT $3")
            .bind(key.as_uuid()).bind(integer(after)?).bind(i64::from(limit)+1).fetch_all(&self.pool).await?;
        let mut attempts = Vec::with_capacity(rows.len());
        for row in rows {
            attempts.push(Attempt {
                sequence: u64::try_from(row.try_get::<i64, _>("sequence")?).map_err(|error| {
                    Error::Invariant(format!("negative history sequence: {error}"))
                })?,
                delivery: row.try_get("delivery")?,
                handler: row.try_get("handler")?,
                number: u32::try_from(row.try_get::<i64, _>("number")?).map_err(|error| {
                    Error::Invariant(format!("invalid attempt number: {error}"))
                })?,
                outcome: serde_json::from_value(row.try_get("outcome")?)?,
            });
        }
        let more = attempts.len() > limit as usize;
        if more {
            attempts.pop();
        }
        let next = if more {
            attempts.last().map(|a| a.sequence)
        } else {
            None
        };
        Ok(HistoryPage { attempts, next })
    }
}

impl<D: Send + Sync + 'static> Engine<D> {
    /// Stage a root in the caller's transaction. The caller owns commit and its uncertainty.
    /// The transaction must use this engine's database; memory cannot join SQL writes.
    pub async fn emit_with_key_in<E: Event>(
        &self,
        tx: &mut Transaction<'_, Pg>,
        event: E,
        key: Key,
    ) -> Result<(), Error> {
        self.inner.types.check::<E>()?;
        if !matches!(self.inner.store.inner, StoreInner::Postgres(_)) {
            return Err(Error::PostgreSqlRequired);
        }
        admit_in(
            tx,
            &self.inner.build,
            key,
            E::NAME,
            serde_json::to_value(event)?,
        )
        .await?;
        Ok(())
    }
}
impl Execution {
    /// Lock current execution authority before domain/funding locks in the same database transaction.
    pub async fn check_current_in(&self, tx: &mut Transaction<'_, Pg>) -> Result<(), Error> {
        if !matches!(self.store.inner, StoreInner::Postgres(_)) {
            return Err(Error::PostgreSqlRequired);
        }
        current(tx, &self.claim, Access::Authority).await?;
        Ok(())
    }
}
impl Postgres {
    /// Like `Backend::claim` but also pulls a fresh root from `source` when the queue is empty.
    /// Holds the source gate's read lock through commit or rollback so callers can fence writes.
    pub(crate) async fn claim_from(
        &self,
        build: &str,
        source: &crate::engine::SourceGate,
    ) -> Result<Option<Claim>, Error> {
        claim_work(&self.pool, build, Some(source)).await
    }
}
