//! Admin (payers, day caps, grants) and the replay record: the small autocommit writes of the app.

use async_trait::async_trait;

use chrono::{DateTime, Utc};
use sqlx::{Connection, PgConnection};
use tracing::Instrument;

use crate::errors::{corrupt, ReplayError, SetupError, Table};
use crate::ids::{AllowanceKey, AnyPayer, Cap, DayCap, IdemKey, PaidRef, Payer, ReplayId};
use crate::reads::{Admin, Applied, Granted, ReplayLedger, ReplayTo};
use crate::span::Span;
use crate::usd::Usd;

use super::codes::ChargeKind;
use super::fault::fault_of;
use super::{cap_cols, declare_payer, since_ms, PgLedger};

#[async_trait]
impl Admin for PgLedger {
    async fn create_payer(&self, p: Payer, cap: DayCap) -> Result<Applied, SetupError> {
        let inserted = declare_payer(&self.core, AnyPayer::Capped(p), cap).await?;
        Ok(if inserted {
            Applied::Now
        } else {
            Applied::Already
        })
    }

    async fn set_day_cap(&self, p: AnyPayer, cap: DayCap) -> Result<(), SetupError> {
        let span = tracing::info_span!(
            Span::SetDayCap.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        self.set_day_cap_in(p, cap).instrument(span).await
    }

    async fn grant(&self, a: &AllowanceKey, add: Cap, key: IdemKey) -> Result<Granted, SetupError> {
        let span = tracing::info_span!(
            Span::Grant.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        self.grant_tx(a, add, key).instrument(span).await
    }
}

impl PgLedger {
    async fn set_day_cap_in(&self, p: AnyPayer, cap: DayCap) -> Result<(), SetupError> {
        let (kind, micro) = cap_cols(cap);
        let t0 = self.core.clock.now();
        let mut conn = self.core.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.core.clock, t0));
        let t1 = self.core.clock.now();
        let r = sqlx::query("UPDATE budget.payer SET day_cap_kind = $2, day_cap_micro_usd = $3, set_at = $4 WHERE payer = $1")
            .bind(p.uuid())
            .bind(kind)
            .bind(micro)
            .bind(self.core.clock.now())
            .execute(&mut *conn)
            .await
            .map_err(|e| fault_of(e, Table::Payer))?;
        tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t1));
        if r.rows_affected() == 0 {
            return Err(SetupError::UnknownPayer(p));
        }
        Ok(())
    }

    async fn grant_tx(
        &self,
        a: &AllowanceKey,
        add: Cap,
        key: IdemKey,
    ) -> Result<Granted, SetupError> {
        let t0 = self.core.clock.now();
        let mut conn = self.core.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.core.clock, t0));
        let t1 = self.core.clock.now();
        let mut tx = conn
            .begin()
            .await
            .map_err(|e| SetupError::Ledger(fault_of(e, Table::Grant)))?;
        let granted = grant_in(&mut tx, a, add, &key, self.core.clock.now()).await?;
        tx.commit()
            .await
            .map_err(|e| SetupError::Ledger(fault_of(e, Table::Grant)))?;
        tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t1));
        Ok(granted)
    }
}

/// `grant`, on the caller's TRANSACTION: `pg_advisory_xact_lock` on the allowance id serializes
/// grants (and nothing waits behind it), then INSERT. A grant never locks the allowance row, so it
/// never blocks a reserve.
pub(super) async fn grant_in(
    conn: &mut PgConnection,
    allowance_key: &AllowanceKey,
    add: Cap,
    key: &IdemKey,
    now: DateTime<Utc>,
) -> Result<Granted, SetupError> {
    let a = allowance_key.allowance();
    let g = |e: sqlx::Error| SetupError::Ledger(fault_of(e, Table::Grant));
    let found: Option<(uuid::Uuid,)> =
        sqlx::query_as("SELECT allowance FROM budget.allowance WHERE allowance = $1")
            .bind(a)
            .fetch_optional(&mut *conn)
            .await
            .map_err(g)?;
    if found.is_none() {
        return Err(SetupError::AllowanceNotOpen(*allowance_key));
    }
    sqlx::query("SELECT pg_advisory_xact_lock(hashtextextended($1::text, 0))")
        .bind(a.uuid().to_string())
        .execute(&mut *conn)
        .await
        .map_err(g)?;
    let same: Option<(i64,)> = sqlx::query_as(
        "SELECT add_micro_usd FROM budget.grant WHERE allowance = $1 AND idempotency_key = $2",
    )
    .bind(a)
    .bind(key.as_str())
    .fetch_optional(&mut *conn)
    .await
    .map_err(g)?;
    if let Some((existing,)) = same {
        if existing != add.usd().col() {
            let Some(Ok(granted)) = Usd::from_col(existing).map(Cap::new) else {
                return Err(SetupError::Ledger(corrupt(Table::Grant)));
            };
            return Err(SetupError::KeyConflict {
                allowance: *allowance_key,
                key: key.clone(),
                granted,
                asked: add,
            });
        }
    } else {
        sqlx::query(
            "INSERT INTO budget.grant (allowance, seq, add_micro_usd, idempotency_key, granted_at)
             SELECT $1, coalesce(max(seq), 0) + 1, $2, $3, $4 FROM budget.grant WHERE allowance = $1",
        )
        .bind(a)
        .bind(add.usd().col())
        .bind(key.as_str())
        .bind(now)
        .execute(&mut *conn)
        .await
        .map_err(g)?;
    }
    let (cap_now,): (i64,) =
        sqlx::query_as("SELECT sum(add_micro_usd)::bigint FROM budget.grant WHERE allowance = $1")
            .bind(a)
            .fetch_one(&mut *conn)
            .await
            .map_err(g)?;
    Ok(Granted {
        cap_now: Usd::from_col(cap_now).ok_or(SetupError::Ledger(corrupt(Table::Grant)))?,
    })
}

#[async_trait]
impl ReplayLedger for PgLedger {
    async fn record_replay(
        &self,
        id: ReplayId,
        to: ReplayTo,
        recorded: Usd,
    ) -> Result<PaidRef, ReplayError> {
        let span = tracing::info_span!(
            Span::RecordReplay.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        self.record_replay_in(id, to, recorded).instrument(span).await
    }
}

impl PgLedger {
    async fn record_replay_in(
        &self,
        id: ReplayId,
        to: ReplayTo,
        recorded: Usd,
    ) -> Result<PaidRef, ReplayError> {
        let id = id.reservation();
        let t0 = self.core.clock.now();
        let mut conn = self.core.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.core.clock, t0));
        let t1 = self.core.clock.now();
        let out: Result<PaidRef, ReplayError> = async {
            let g = |e: sqlx::Error| ReplayError::Ledger(fault_of(e, Table::Reservation));
            let (payer, allowance, meter): (uuid::Uuid, Option<uuid::Uuid>, Option<uuid::Uuid>) =
                match to {
                    ReplayTo::Cap(key) => {
                        let m = key.meter();
                        let row: Option<(uuid::Uuid, uuid::Uuid)> = sqlx::query_as(
                        "SELECT a.payer, m.allowance FROM budget.meter m JOIN budget.allowance a ON a.allowance = m.allowance WHERE m.meter = $1",
                    )
                    .bind(m)
                    .fetch_optional(&mut *conn)
                    .await
                    .map_err(g)?;
                        let (p, a) = row.ok_or(ReplayError::UnknownCap(key))?;
                        (p, Some(a), Some(m.uuid()))
                    }
                    ReplayTo::Ambient(p) => {
                        let row: Option<(i32,)> = sqlx::query_as(
                            "SELECT 1 FROM budget.payer WHERE payer = $1 AND use_kind = 'ambient'",
                        )
                        .bind(p)
                        .fetch_optional(&mut *conn)
                        .await
                        .map_err(g)?;
                        row.ok_or(ReplayError::UnknownPayer(AnyPayer::Ambient(p)))?;
                        (p.uuid(), None, None)
                    }
                };
            let now = self.core.clock.now();
            let inserted: Option<(uuid::Uuid,)> = sqlx::query_as(
                "INSERT INTO budget.reservation (id, payer, allowance, meter, day, held_micro_usd, charge, charged_micro_usd,
                                             recorded_micro_usd, created_at, settled_at)
             VALUES ($1, $2, $3, $4, ($5 AT TIME ZONE 'UTC')::date, 0, 'replayed', 0, $6, $5, $5)
             ON CONFLICT (id) DO NOTHING RETURNING id",
            )
            .bind(id)
            .bind(payer)
            .bind(allowance)
            .bind(meter)
            .bind(now)
            .bind(recorded.col())
            .fetch_optional(&mut *conn)
            .await
            .map_err(g)?;
            if inserted.is_some() {
                return Ok(PaidRef::new(id));
            }
            let (charge, rec, row_payer, row_allowance): (
                Option<String>,
                Option<i64>,
                uuid::Uuid,
                Option<uuid::Uuid>,
            ) = sqlx::query_as(
                "SELECT charge, recorded_micro_usd, payer, allowance FROM budget.reservation WHERE id = $1",
            )
            .bind(id)
            .fetch_one(&mut *conn)
            .await
            .map_err(g)?;
            if row_payer != payer || row_allowance != allowance {
                return Err(ReplayError::OtherOwner { reservation: id });
            }
            match (charge.as_deref().and_then(ChargeKind::from_col), rec) {
                (Some(ChargeKind::Replayed), Some(r)) if r == recorded.col() => Ok(PaidRef::new(id)),
                (Some(ChargeKind::Replayed), Some(r)) => Err(ReplayError::OtherAmount {
                    reservation: id,
                    recorded: Usd::from_col(r)
                        .ok_or(ReplayError::Ledger(corrupt(Table::Reservation)))?,
                    attempted: recorded,
                }),
                (Some(ChargeKind::Replayed), None) => Err(ReplayError::Ledger(corrupt(Table::Reservation))),
                _ => Err(ReplayError::IsRealCall { reservation: id }),
            }
        }
        .await;
        tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t1));
        out
    }
}
