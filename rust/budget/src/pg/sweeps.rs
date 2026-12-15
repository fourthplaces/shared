//! Sweeps (the app's crash bookkeeping, never money): what turns an orphaned `InFlight` into
//! `Unknown` and seals an abandoned attempt `Swept`. Every close is Unknown with `ended = lost`,
//! oldest first by `(created_at, id)`, and none of them touches a counter (Rule U), so none needs a
//! counter lock. The seal takes meter locks only, root to leaf.

use std::num::NonZeroU32;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::{Connection, PgConnection};
use tracing::Instrument;
use uuid::Uuid;

use crate::errors::{corrupt, LedgerFault, LifecycleError, ReadError, Table};
use crate::ids::{MeterState, SealReason, WorkKey};
use crate::reads::{
    sweep_cutoff, Abandon, AbandonedSweep, Applied, Cursor, Page, Stale, StaleMeters, Sweeps,
};
use crate::span::Span;
use crate::usd::Usd;

use super::amount::usd_of_numeric;
use super::caps::{lock_family, opened_by_of, seal_rows};
use super::codes::{OpenedBy, StateCol};
use super::fault::fault_of;
use super::{since_ms, PgLedger};

/// Which open holds a sweep closes.
enum Closing<'a> {
    /// Every payer's open meterless holds.
    Ambient,
    /// The listed meters and every meter below them.
    Families(&'a [Uuid]),
}

/// Closes up to `limit` open holds oldest first, as Unknown with `ended = lost`. Returns
/// `(closed, held)`.
async fn close_rows(
    conn: &mut PgConnection,
    closing: Closing<'_>,
    cutoff: DateTime<Utc>,
    close_sealed_immediately: bool,
    now: DateTime<Utc>,
    limit: i64,
) -> Result<(u64, Usd), LedgerFault> {
    // A recursive CTE named `fam`: the listed meters and every meter below them. Ambient has no
    // family; its `$4` is bound only so both shapes take the same four parameters.
    // When `older_than == 0` (`close_sealed_immediately`), a sealed meter can never accept new
    // holds, so ignore `created_at <= $1` on sealed meters to prevent 1ms cross-host NTP skew from
    // stranding open holds after `seal_swept` / `finish`.
    let (cte, pred, listed) = match closing {
        Closing::Ambient => (
            "WITH fam AS (SELECT NULL::uuid AS meter, ''::text AS state WHERE $4::uuid[] IS NULL)",
            "meter IS NULL AND created_at <= $1",
            &[][..],
        ),
        Closing::Families(ids) => {
            let pred = if close_sealed_immediately {
                "meter IN (SELECT meter FROM fam) AND (created_at <= $1 OR meter IN (SELECT meter FROM fam WHERE state = 'sealed'))"
            } else {
                "meter IN (SELECT meter FROM fam) AND created_at <= $1"
            };
            (
                "WITH RECURSIVE fam AS (
                     SELECT meter, state FROM budget.meter WHERE meter = ANY($4)
                     UNION ALL SELECT m.meter, m.state FROM budget.meter m JOIN fam f ON m.parent = f.meter)",
                pred,
                ids,
            )
        }
    };
    let sql = format!(
        "{cte}, picked AS (
             SELECT id FROM budget.reservation
              WHERE charge IS NULL AND {pred}
              ORDER BY created_at, id LIMIT $2
                FOR NO KEY UPDATE SKIP LOCKED),
         closed AS (
         UPDATE budget.reservation r
            SET charge = 'unknown', ended = 'lost', settled_at = $3
           FROM picked p WHERE r.id = p.id AND r.charge IS NULL
         RETURNING r.held_micro_usd)
         SELECT count(*)::bigint, coalesce(sum(held_micro_usd), 0)::text FROM closed"
    );
    // Summed in SQL (exact) and read as a `Usd` after the UPDATE has committed, as in the fake: a
    // total no `Usd` can say is a typed fault, never a wrapped i64 sum.
    let (closed, held): (i64, String) = sqlx::query_as(&sql)
        .bind(cutoff)
        .bind(limit)
        .bind(now)
        .bind(listed)
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| fault_of(e, Table::Reservation))?;
    Ok((
        u64::try_from(closed).map_err(|_cause| corrupt(Table::Reservation))?,
        usd_of_numeric(&held, Table::Reservation)?,
    ))
}

#[async_trait]
impl Sweeps for PgLedger {
    async fn seal_swept(&self, cap: &WorkKey) -> Result<Applied, LifecycleError> {
        let span = tracing::info_span!(
            Span::SealSwept.name(),
            rows = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        let t0 = self.core.clock.now();
        let r = self.seal_swept_in(cap).instrument(span.clone()).await;
        span.record("exec_ms", since_ms(&self.core.clock, t0));
        r
    }

    async fn stale_open_meters(
        &self,
        older_than: Duration,
        page: Page,
    ) -> Result<StaleMeters, ReadError> {
        let span = tracing::info_span!(
            Span::StaleOpenMeters.name(),
            rows = tracing::field::Empty,
            more = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        let t0 = self.core.clock.now();
        let r = self
            .stale_open_meters_in(older_than, page)
            .instrument(span.clone())
            .await;
        span.record("exec_ms", since_ms(&self.core.clock, t0));
        r
    }

    async fn close_abandoned(
        &self,
        t: Abandon<'_>,
        older_than: Duration,
        limit: NonZeroU32,
    ) -> Result<AbandonedSweep, LedgerFault> {
        let span = tracing::info_span!(
            Span::CloseAbandoned.name(),
            rows = tracing::field::Empty,
            more = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        let t0 = self.core.clock.now();
        let r = self
            .close_abandoned_in(t, older_than, limit)
            .instrument(span.clone())
            .await;
        span.record("exec_ms", since_ms(&self.core.clock, t0));
        r
    }
}

/// `(oldest aged hold's created_at, its id, root state, root sealed_reason, root work_key)`.
type StaleRow = (DateTime<Utc>, Uuid, String, Option<String>, Option<Uuid>);

impl PgLedger {
    async fn seal_swept_in(&self, cap: &WorkKey) -> Result<Applied, LifecycleError> {
        let meter = cap.meter();
        let mut conn = self.core.acquire().await?;
        let mut tx = conn.begin().await.map_err(|e| fault_of(e, Table::Meter))?;
        let root: Option<(String, Option<Uuid>, String)> =
            sqlx::query_as("SELECT state, parent, opened_by FROM budget.meter WHERE meter = $1")
                .bind(meter)
                .fetch_optional(&mut *tx)
                .await
                .map_err(|e| fault_of(e, Table::Meter))?;
        let (state, parent, opened_by) = root.ok_or(LifecycleError::CapNotOpen(*cap))?;
        if parent.is_some() {
            return Err(LifecycleError::CapNotOpen(*cap));
        }
        match opened_by_of(&opened_by)? {
            OpenedBy::Callback => {}
            OpenedBy::Named => return Err(LifecycleError::NamedWork(*cap)),
        }
        if StateCol::from_col(&state) == Some(StateCol::Sealed) {
            return Ok(Applied::Already);
        }
        let family = lock_family(&mut tx, meter)
            .await?
            .ok_or(LifecycleError::CapNotOpen(*cap))?;
        // The state read above ran before the locks: an owner's seal may have committed in between,
        // and then this call sealed nothing and must not say it did.
        let sealed = seal_rows(&mut tx, &family, SealReason::Swept, self.core.clock.now()).await?;
        tx.commit().await.map_err(|e| fault_of(e, Table::Meter))?;
        tracing::Span::current().record("rows", sealed);
        Ok(if sealed == 0 {
            Applied::Already
        } else {
            Applied::Now
        })
    }

    async fn stale_open_meters_in(
        &self,
        older_than: Duration,
        page: Page,
    ) -> Result<StaleMeters, ReadError> {
        if let Some(c) = &page.after {
            if c.older_than != older_than {
                return Err(ReadError::CursorMismatch);
            }
        }
        let Some(cut) = sweep_cutoff(older_than, self.core.clock.now()) else {
            return Ok(StaleMeters {
                meters: Vec::new(),
                next: None,
            });
        };
        let limit = i64::from(page.limit.get());
        let (after_at, after_id) = match &page.after {
            Some(c) => (Some(c.created_at), Some(c.id)),
            None => (None, None),
        };
        let mut conn = self.core.acquire().await?;
        // One row per ROOT meter (a nested cap is listed by its root), keyed by its oldest aged
        // open hold: keyset paging cannot be starved by live long holds ahead of a dead meter.
        let rows: Vec<StaleRow> = sqlx::query_as(
            "WITH RECURSIVE up AS (
                 SELECT r.created_at, r.id, m.meter AS at, m.parent
                   FROM budget.reservation r JOIN budget.meter m ON m.meter = r.meter
                  WHERE r.charge IS NULL AND r.created_at <= $1
                 UNION ALL
                 SELECT u.created_at, u.id, m.meter, m.parent
                   FROM up u JOIN budget.meter m ON m.meter = u.parent),
             oldest AS (
                 SELECT DISTINCT ON (at) at AS root, created_at, id FROM up WHERE parent IS NULL
                  ORDER BY at, created_at, id)
             SELECT o.created_at, o.id, rm.state, rm.sealed_reason, rm.work_key
               FROM oldest o JOIN budget.meter rm ON rm.meter = o.root
              WHERE ($2::timestamptz IS NULL OR (o.created_at, o.id) > ($2, $3))
              ORDER BY o.created_at, o.id LIMIT $4",
        )
        .bind(cut)
        .bind(after_at)
        .bind(after_id)
        .bind(limit + 1)
        .fetch_all(&mut *conn)
        .await
        .map_err(|e| ReadError::Ledger(fault_of(e, Table::Reservation)))?;
        let take = usize::try_from(limit).unwrap_or(usize::MAX);
        let more = rows.len() > take;
        let mut meters = Vec::new();
        let mut last = None;
        for (created_at, id, state, reason, work_key) in rows.into_iter().take(take) {
            let bad = |_e| ReadError::Ledger(corrupt(Table::Meter));
            let key = work_key
                .map(WorkKey::from_column)
                .ok_or(ReadError::Ledger(corrupt(Table::Meter)))?
                .map_err(bad)?;
            let state = match (StateCol::from_col(&state), reason.as_deref()) {
                (Some(StateCol::Open), None) => MeterState::Open,
                (Some(StateCol::Sealed), Some(r)) => MeterState::Sealed(
                    SealReason::from_col(r).ok_or(ReadError::Ledger(corrupt(Table::Meter)))?,
                ),
                _ => return Err(ReadError::Ledger(corrupt(Table::Meter))),
            };
            meters.push(Stale { key, state });
            last = Some((created_at, id));
        }
        tracing::Span::current().record("rows", meters.len() as u64);
        tracing::Span::current().record("more", more);
        let next = match (more, last) {
            (true, Some((created_at, id))) => Some(Cursor {
                older_than,
                created_at,
                id,
            }),
            _ => None,
        };
        Ok(StaleMeters { meters, next })
    }

    async fn close_abandoned_in(
        &self,
        t: Abandon<'_>,
        older_than: Duration,
        limit: NonZeroU32,
    ) -> Result<AbandonedSweep, LedgerFault> {
        let now = self.core.clock.now();
        let Some(cut) = sweep_cutoff(older_than, now) else {
            return Ok(AbandonedSweep {
                closed: 0,
                held: Usd::ZERO,
                more: false,
            });
        };
        let want = i64::from(limit.get());
        let mut conn = self.core.acquire().await?;
        let close_sealed_immediately = older_than.is_zero();
        let (closed, held) = match t {
            Abandon::Ambient => {
                close_rows(&mut conn, Closing::Ambient, cut, false, now, want).await?
            }
            // An unknown cap closes nothing: its family is empty.
            Abandon::Caps(caps) => {
                let ids: Vec<Uuid> = caps.iter().map(|k| k.meter().uuid()).collect();
                if ids.is_empty() {
                    (0, Usd::ZERO)
                } else {
                    close_rows(
                        &mut conn,
                        Closing::Families(&ids),
                        cut,
                        close_sealed_immediately,
                        now,
                        want,
                    )
                    .await?
                }
            }
        };
        let more = i64::try_from(closed).is_ok_and(|c| c == want);
        tracing::Span::current().record("rows", closed);
        tracing::Span::current().record("more", more);
        Ok(AbandonedSweep { closed, held, more })
    }
}
