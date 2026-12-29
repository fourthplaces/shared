//! Reads: no locks, statement-level snapshot, derived from the view `budget.reservation_charge`
//! (the ONE derivation of a charge). Never polled except `admission`.

use std::fmt;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::{PgConnection, PgPool, Row};
use tracing::Instrument;
use uuid::Uuid;

use crate::config::Clock;
use crate::errors::{corrupt, LedgerFault, ReadError, Table};
use crate::ids::{AllowanceKey, AnyPayer, Day, DayCap, MeterId, ReservationId, WorkKey};
use crate::span::Span;
use crate::reads::{
    next_utc_reset, Admission, Buckets, Ceiling, Charge, Counted, CounterKind, DayReads, Drift,
    OverrunRecord, Parts, Reads, Room, Scope, Today,
};
use crate::usd::{HoldKind, Usd};

use super::amount::usd_of_numeric;
use super::codes::ChargeKind;
use super::engine::{hold_of, reservation_ids_on};
use super::fault::{fault_of, read_fault, read_fault_of};
use super::{acquire_pool, cap_of, since_ms, PgLedger};

/// The money sums leave Postgres as `text` (see `amount`): a sum of many rows can exceed one `Usd`, and
/// an `::bigint` cast would raise 22003 on the very figure the caller needs named. Counts stay
/// `bigint`: a row count cannot reach 2^63.
pub(super) const AGGREGATES: &str = "
    count(*)::bigint AS reservations,
    coalesce(sum(held_micro_usd) FILTER (WHERE charge_kind = 'held'), 0)::text AS held,
    (count(*) FILTER (WHERE charge_kind = 'held'))::bigint AS held_calls,
    coalesce(sum(amount_micro_usd) FILTER (WHERE charge_kind = 'unknown'), 0)::text AS unknown_bound,
    (count(*) FILTER (WHERE charge_kind = 'unknown'))::bigint AS unknown_calls,
    (count(*) FILTER (WHERE charge_kind = 'unknown' AND ended = 'lost'))::bigint AS unknown_lost_calls,
    coalesce(sum(amount_micro_usd) FILTER (WHERE charge_kind = 'stated' AND amount_micro_usd > 0), 0)::text AS stated,
    (count(*) FILTER (WHERE charge_kind = 'stated' AND amount_micro_usd > 0))::bigint AS stated_calls,
    coalesce(sum(amount_micro_usd) FILTER (WHERE charge_kind = 'unclaimed' AND amount_micro_usd > 0), 0)::text AS unclaimed,
    (count(*) FILTER (WHERE charge_kind = 'unclaimed' AND amount_micro_usd > 0))::bigint AS unclaimed_calls,
    (count(*) FILTER (WHERE charge_kind IN ('stated','unclaimed') AND amount_micro_usd = 0))::bigint AS free_calls,
    coalesce(sum(amount_micro_usd) FILTER (WHERE charge_kind = 'replayed'), 0)::text AS replayed,
    (count(*) FILTER (WHERE charge_kind = 'replayed'))::bigint AS replayed_calls,
    (count(*) FILTER (WHERE charge_kind = 'voided'))::bigint AS voided_calls,
    coalesce(sum(excess_micro_usd), 0)::text AS overrun,
    (count(*) FILTER (WHERE listed IS TRUE))::bigint AS listed_calls,
    coalesce(sum(listed_micro_usd), 0)::text AS listed";

pub(super) fn parts_of(row: &PgRow) -> Result<Buckets, LedgerFault> {
    let g = |e: sqlx::Error| fault_of(e, Table::Reservation);
    let n = |c: &str| -> Result<u64, LedgerFault> {
        let v: i64 = row.try_get(c).map_err(g)?;
        u64::try_from(v).map_err(|_cause| corrupt(Table::Reservation))
    };
    let u = |c: &str| -> Result<Usd, LedgerFault> {
        let v: String = row.try_get(c).map_err(g)?;
        usd_of_numeric(&v, Table::Reservation)
    };
    let p = Parts {
        stated: u("stated")?,
        stated_calls: n("stated_calls")?,
        unclaimed: u("unclaimed")?,
        unclaimed_calls: n("unclaimed_calls")?,
        free_calls: n("free_calls")?,
        unknown_bound: u("unknown_bound")?,
        unknown_calls: n("unknown_calls")?,
        unknown_lost_calls: n("unknown_lost_calls")?,
        held: u("held")?,
        held_calls: n("held_calls")?,
        replayed: u("replayed")?,
        replayed_calls: n("replayed_calls")?,
        voided_calls: n("voided_calls")?,
        reservations: n("reservations")?,
        overrun: u("overrun")?,
        listed_calls: n("listed_calls")?,
        listed: u("listed")?,
    };
    // The parts each fit; their SUM may not, and that is a total no `Usd` can say, not a bad row.
    Buckets::from_parts(p).ok_or(LedgerFault::OutOfRange {
        table: Table::Reservation.name(),
    })
}

/// Whether a counter's `numeric::text` is the amount zero; a figure `Usd` cannot say is not zero.
fn is_zero(text: &str) -> bool {
    usd_of_numeric(text, Table::PayerDay).is_ok_and(|u| u == Usd::ZERO)
}

/// ONE aggregate over a scope, on the caller's connection (so `Work::finish` stays on its one
/// connection).
pub(crate) async fn buckets_on(
    conn: &mut PgConnection,
    over: Counted,
) -> Result<Buckets, LedgerFault> {
    let sql = match &over {
        Counted::Meter(_) => format!(
            "WITH RECURSIVE fam AS (
                 SELECT meter FROM budget.meter WHERE meter = $1
                 UNION ALL SELECT m.meter FROM budget.meter m JOIN fam f ON m.parent = f.meter
             ),
             ids AS MATERIALIZED (
                 SELECT array_agg(DISTINCT meter) AS arr FROM fam
             )
             SELECT {AGGREGATES}
               FROM budget.reservation_charge r, ids
              WHERE r.meter IS NOT NULL AND r.meter = ANY(ids.arr)"
        ),
        Counted::Allowance(_) => {
            format!("SELECT {AGGREGATES} FROM budget.reservation_charge WHERE allowance = $1")
        }
        Counted::PayerDay(..) => {
            format!(
                "SELECT {AGGREGATES} FROM budget.reservation_charge WHERE payer = $1 AND day = $2"
            )
        }
    };
    let query = sqlx::query(&sql);
    let query = match over {
        Counted::Meter(m) => query.bind(m.uuid()),
        Counted::Allowance(a) => query.bind(a.uuid()),
        Counted::PayerDay(p, d) => query.bind(p.uuid()).bind(d.date()),
    };
    let row = query
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| fault_of(e, Table::Reservation))?;
    parts_of(&row)
}

fn charge_of_view(
    kind: &str,
    amount: i64,
    held: i64,
    hold_kind: Option<&str>,
) -> Result<Charge, LedgerFault> {
    let u = |n: i64| Usd::from_col(n).ok_or_else(|| corrupt(Table::Reservation));
    let kind = ChargeKind::from_col(kind).ok_or_else(|| corrupt(Table::Reservation))?;
    Ok(match kind {
        ChargeKind::Held => Charge::Held(u(held)?),
        ChargeKind::Unknown => Charge::Unknown {
            bound: hold_of(u(held)?, hold_kind)?,
        },
        ChargeKind::Stated => Charge::Stated(u(amount)?),
        ChargeKind::Unclaimed => Charge::Unclaimed(u(amount)?),
        ChargeKind::Voided => Charge::Voided,
        ChargeKind::Replayed => Charge::Replayed(u(amount)?),
    })
}

/// Read-only PostgreSQL adapter for timeless [`Reads`]. Starts no settlement worker, holds no
/// write methods, needs no clock, and never writes to the database.
#[derive(Clone)]
pub struct Reader {
    pool: PgPool,
    clock: Option<Clock>,
}

impl fmt::Debug for Reader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Reader(..)")
    }
}

impl Reader {
    /// Creates a clock-free, read-only adapter over `pool`.
    /// Safe on a `default_transaction_read_only = on` pool.
    pub fn new(pool: PgPool) -> Reader {
        Reader { pool, clock: None }
    }

    pub(crate) fn with_clock(pool: PgPool, clock: Clock) -> Reader {
        Reader {
            pool,
            clock: Some(clock),
        }
    }

    async fn conn(&self) -> Result<sqlx::pool::PoolConnection<sqlx::Postgres>, LedgerFault> {
        acquire_pool(&self.pool, self.clock.as_ref()).await
    }

    /// `missing` when the row `of` names is not there: a read of an unopened scope is a refusal,
    /// never a zero.
    async fn require(
        &self,
        conn: &mut PgConnection,
        of: Counted,
        missing: ReadError,
    ) -> Result<(), ReadError> {
        let sql = match of {
            Counted::Meter(_) => "SELECT 1 FROM budget.meter WHERE meter = $1",
            Counted::Allowance(_) => "SELECT 1 FROM budget.allowance WHERE allowance = $1",
            Counted::PayerDay(..) => "SELECT 1 FROM budget.payer WHERE payer = $1",
        };
        let id = match of {
            Counted::Meter(m) => m.uuid(),
            Counted::Allowance(a) => a.uuid(),
            Counted::PayerDay(p, _) => p.uuid(),
        };
        let found: Option<(i32,)> = sqlx::query_as(sql)
            .bind(id)
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| read_fault(e, Table::Meter))?;
        found.map(|_| ()).ok_or(missing)
    }
}

#[async_trait]
impl Reads for Reader {
    async fn work_reservations(
        &self,
        root: WorkKey,
        children: &[WorkKey],
    ) -> Result<Option<Vec<ReservationId>>, LedgerFault> {
        reservation_ids_on(&self.pool, MeterId::named_path(root, children)).await
    }

    async fn work_spend(
        &self,
        root: WorkKey,
        children: &[WorkKey],
    ) -> Result<Option<Buckets>, ReadError> {
        let meter = MeterId::named_path(root, children);
        match self.spend_in(Counted::Meter(meter), ReadError::CapNotOpen(root)).await {
            Ok(buckets) => Ok(Some(buckets)),
            Err(ReadError::CapNotOpen(_)) => Ok(None),
            Err(other) => Err(other),
        }
    }

    async fn spend(&self, of: Scope) -> Result<Buckets, ReadError> {
        let span = tracing::info_span!(
            Span::Spend.name(),
            rows_scanned = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        let t0 = self.clock.as_ref().map(Clock::now);
        let (of, missing) = of.resolve();
        let r = self.spend_in(of, missing).instrument(span.clone()).await?;
        span.record("rows_scanned", r.parts().reservations);
        if let (Some(clock), Some(t0)) = (self.clock.as_ref(), t0) {
            span.record("exec_ms", since_ms(clock, t0));
        }
        Ok(r)
    }

    async fn spend_each(
        &self,
        caps: &[WorkKey],
    ) -> Result<Vec<(WorkKey, Option<Buckets>)>, LedgerFault> {
        let span = tracing::info_span!(
            Span::SpendEach.name(),
            rows_scanned = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        self.spend_each_in(caps).instrument(span).await
    }

    async fn admission(&self, of: Scope) -> Result<Admission, ReadError> {
        let span = tracing::info_span!(Span::Admission.name(), exec_ms = tracing::field::Empty);
        let (of, missing) = of.resolve();
        self.admission_in(of, missing).instrument(span).await
    }

    async fn room(&self, of: &AllowanceKey) -> Result<Room, ReadError> {
        let span = tracing::info_span!(Span::Room.name(), exec_ms = tracing::field::Empty);
        self.room_in(*of).instrument(span).await
    }

    async fn overrun(&self, cap: &WorkKey) -> Result<Option<OverrunRecord>, ReadError> {
        let span = tracing::info_span!(Span::Overrun.name(), exec_ms = tracing::field::Empty);
        self.overrun_in(cap.meter(), ReadError::CapNotOpen(*cap))
            .instrument(span)
            .await
    }

    async fn audit(&self, of: Scope) -> Result<Vec<Drift>, ReadError> {
        let span = tracing::info_span!(
            Span::Audit.name(),
            rows_scanned = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        let (of, missing) = of.resolve();
        self.audit_in(of, missing).instrument(span).await
    }

    async fn cost_of(&self, ids: &[ReservationId]) -> Result<Vec<Option<Charge>>, LedgerFault> {
        let span = tracing::info_span!(
            Span::CostOf.name(),
            ids = ids.len(),
            chunks = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        self.cost_of_in(ids).instrument(span).await
    }
}

impl PgLedger {
    fn reader(&self) -> Reader {
        Reader::with_clock(self.core.pool.clone(), self.core.clock.clone())
    }

    #[cfg(feature = "contract-suite")]
    pub(crate) async fn spend_in(
        &self,
        of: Counted,
        missing: ReadError,
    ) -> Result<Buckets, ReadError> {
        self.reader().spend_in(of, missing).await
    }

    #[cfg(feature = "contract-suite")]
    pub(crate) async fn admission_in(
        &self,
        of: Counted,
        missing: ReadError,
    ) -> Result<Admission, ReadError> {
        self.reader().admission_in(of, missing).await
    }

    #[cfg(feature = "contract-suite")]
    pub(crate) async fn audit_in(
        &self,
        of: Counted,
        missing: ReadError,
    ) -> Result<Vec<Drift>, ReadError> {
        self.reader().audit_in(of, missing).await
    }

    #[cfg(feature = "contract-suite")]
    pub(crate) async fn overrun_in(
        &self,
        m: MeterId,
        missing: ReadError,
    ) -> Result<Option<OverrunRecord>, ReadError> {
        self.reader().overrun_in(m, missing).await
    }
}

#[async_trait]
impl Reads for PgLedger {
    async fn work_reservations(
        &self,
        root: WorkKey,
        children: &[WorkKey],
    ) -> Result<Option<Vec<ReservationId>>, LedgerFault> {
        self.reader().work_reservations(root, children).await
    }

    async fn work_spend(
        &self,
        root: WorkKey,
        children: &[WorkKey],
    ) -> Result<Option<Buckets>, ReadError> {
        self.reader().work_spend(root, children).await
    }

    async fn spend(&self, of: Scope) -> Result<Buckets, ReadError> {
        self.reader().spend(of).await
    }

    async fn spend_each(
        &self,
        caps: &[WorkKey],
    ) -> Result<Vec<(WorkKey, Option<Buckets>)>, LedgerFault> {
        self.reader().spend_each(caps).await
    }

    async fn admission(&self, of: Scope) -> Result<Admission, ReadError> {
        self.reader().admission(of).await
    }

    async fn room(&self, of: &AllowanceKey) -> Result<Room, ReadError> {
        self.reader().room(of).await
    }

    async fn overrun(&self, cap: &WorkKey) -> Result<Option<OverrunRecord>, ReadError> {
        self.reader().overrun(cap).await
    }

    async fn audit(&self, of: Scope) -> Result<Vec<Drift>, ReadError> {
        self.reader().audit(of).await
    }

    async fn cost_of(&self, ids: &[ReservationId]) -> Result<Vec<Option<Charge>>, LedgerFault> {
        self.reader().cost_of(ids).await
    }
}

#[async_trait]
impl DayReads for PgLedger {
    async fn today(&self, p: AnyPayer) -> Result<Today, ReadError> {
        let span = tracing::info_span!(
            Span::Today.name(),
            rows_scanned = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        self.today_in(p).instrument(span).await
    }
}

impl Reader {
    pub(crate) async fn spend_in(
        &self,
        of: Counted,
        missing: ReadError,
    ) -> Result<Buckets, ReadError> {
        let mut conn = self.conn().await?;
        self.require(&mut conn, of, missing).await?;
        buckets_on(&mut conn, of).await.map_err(read_fault_of)
    }

    async fn spend_each_in(
        &self,
        caps: &[WorkKey],
    ) -> Result<Vec<(WorkKey, Option<Buckets>)>, LedgerFault> {
        let mut conn = self.conn().await?;
        let sql = format!(
            "SELECT (m.meter IS NOT NULL) AS opened, a.*
               FROM unnest($1::uuid[]) WITH ORDINALITY AS k(meter, ord)
               LEFT JOIN budget.meter m ON m.meter = k.meter
               LEFT JOIN LATERAL (
                   WITH RECURSIVE fam AS (
                       SELECT k.meter AS meter
                       UNION ALL SELECT c.meter FROM budget.meter c JOIN fam f ON c.parent = f.meter
                   ),
                   ids AS MATERIALIZED (
                       SELECT array_agg(DISTINCT meter) AS arr FROM fam
                   )
                   SELECT {AGGREGATES}
                     FROM budget.reservation_charge r, ids
                    WHERE r.meter IS NOT NULL AND r.meter = ANY(ids.arr)
               ) a ON true
              ORDER BY k.ord"
        );
        let rows = sqlx::query(&sql)
            .bind(caps.iter().map(|k| k.meter().uuid()).collect::<Vec<Uuid>>())
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| fault_of(e, Table::Reservation))?;
        // One row per input key, in input order (the ordinality join), so the key is the input's.
        if rows.len() != caps.len() {
            return Err(corrupt(Table::Meter));
        }
        rows.iter()
            .zip(caps)
            .map(|(row, key)| {
                let opened: bool = row
                    .try_get("opened")
                    .map_err(|e| fault_of(e, Table::Meter))?;
                Ok((*key, if opened { Some(parts_of(row)?) } else { None }))
            })
            .collect()
    }

    pub(crate) async fn admission_in(
        &self,
        of: Counted,
        missing: ReadError,
    ) -> Result<Admission, ReadError> {
        let mut conn = self.conn().await?;
        let g = |e: sqlx::Error| read_fault(e, Table::Meter);
        let table = match of {
            Counted::Allowance(_) => Table::Allowance,
            Counted::Meter(_) => Table::Meter,
            Counted::PayerDay(..) => Table::PayerDay,
        };
        // Counters are `numeric`: read as text, converted once (`amount`).
        let row: Option<(String, String)> = match of {
            Counted::Allowance(a) => sqlx::query_as("SELECT spent_micro_usd::text, unconfirmed_micro_usd::text FROM budget.allowance WHERE allowance = $1")
                .bind(a)
                .fetch_optional(&mut *conn)
                .await
                .map_err(g)?,
            Counted::Meter(m) => sqlx::query_as("SELECT spent_micro_usd::text, unconfirmed_micro_usd::text FROM budget.meter WHERE meter = $1")
                .bind(m)
                .fetch_optional(&mut *conn)
                .await
                .map_err(g)?,
            Counted::PayerDay(payer, day) => sqlx::query_as(
                "SELECT a.o_spent_micro_usd::text, a.o_unconfirmed_micro_usd::text
                   FROM budget.payer p
                   CROSS JOIN LATERAL budget.day_admission(p.payer, $2, false) a
                  WHERE p.payer = $1",
            )
            .bind(payer.uuid())
            .bind(day.date())
            .fetch_optional(&mut *conn)
            .await
            .map_err(g)?,
        };
        let Some((spent, unconfirmed)) = row else {
            return Err(missing);
        };
        let u = |n: &str| usd_of_numeric(n, table).map_err(ReadError::Ledger);
        Ok(Admission {
            counted: Ceiling::new(u(&spent)?),
            unconfirmed: u(&unconfirmed)?,
        })
    }

    async fn room_in(&self, key: AllowanceKey) -> Result<Room, ReadError> {
        let t0 = self.clock.as_ref().map(Clock::now);
        let mut conn = self.conn().await?;
        // One statement, so the cap and the counter are one snapshot. The LEFT JOIN keeps an
        // allowance with no grant row visible, as a NULL cap, instead of reading as not open.
        let row: Option<(Option<String>, String)> = sqlx::query_as(
            "SELECT c.max_micro_usd::text, a.spent_micro_usd::text
               FROM budget.allowance a LEFT JOIN budget.allowance_cap c ON c.allowance = a.allowance
              WHERE a.allowance = $1",
        )
        .bind(key.allowance())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| read_fault(e, Table::Allowance))?;
        let (cap, counted) = row.ok_or(ReadError::AllowanceNotOpen(key))?;
        // The same rule as the reserve (C76): a missing cap is a corrupt row, never "no cap".
        let cap = cap.ok_or(ReadError::Ledger(corrupt(Table::Grant)))?;
        let room = Room {
            cap: usd_of_numeric(&cap, Table::Grant).map_err(ReadError::Ledger)?,
            counted: Ceiling::new(
                usd_of_numeric(&counted, Table::Allowance).map_err(ReadError::Ledger)?,
            ),
        };
        if let (Some(clock), Some(t0)) = (self.clock.as_ref(), t0) {
            tracing::Span::current().record("exec_ms", since_ms(clock, t0));
        }
        Ok(room)
    }

    pub(crate) async fn overrun_in(
        &self,
        m: MeterId,
        missing: ReadError,
    ) -> Result<Option<OverrunRecord>, ReadError> {
        let mut conn = self.conn().await?;
        let row: Option<(Option<DateTime<Utc>>, Option<String>, String)> = sqlx::query_as(
            "SELECT overrun_at, overrun_kind, overrun_micro_usd::text FROM budget.meter WHERE meter = $1",
        )
        .bind(m)
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| read_fault(e, Table::Meter))?;
        let (at, kind, excess) = row.ok_or(missing)?;
        let (Some(at), Some(kind)) = (at, kind) else {
            return Ok(None);
        };
        let kind = HoldKind::from_col(&kind).ok_or(ReadError::Ledger(corrupt(Table::Meter)))?;
        let excess = usd_of_numeric(&excess, Table::Meter).map_err(ReadError::Ledger)?;
        Ok(Some(OverrunRecord { at, kind, excess }))
    }

    pub(crate) async fn audit_in(
        &self,
        of: Counted,
        missing: ReadError,
    ) -> Result<Vec<Drift>, ReadError> {
        let mut conn = self.conn().await?;
        let g = |e: sqlx::Error| read_fault(e, Table::Reservation);
        // ONE statement per scope: existence check, stored counters, and recomputed sums must read
        // the same Postgres MVCC snapshot so concurrent reservations/settles never report false drift.
        // Both sides are `numeric`, read as text: a counter and its recomputation may exceed one `Usd`.
        let (stored, recomputed, table): (Option<(String, String)>, (String, String), Table) =
            match of {
                Counted::Allowance(a) => {
                    let row: Option<(String, String, String, String)> = sqlx::query_as(
                        "SELECT a.spent_micro_usd::text, a.unconfirmed_micro_usd::text,
                                r.counted, r.unconfirmed
                           FROM budget.allowance a
                           CROSS JOIN (
                               SELECT coalesce(sum(counted_micro_usd), 0)::text AS counted,
                                      coalesce(sum(unconfirmed_micro_usd), 0)::text AS unconfirmed
                                 FROM budget.reservation_charge
                                WHERE allowance = $1
                           ) r
                          WHERE a.allowance = $1",
                    )
                    .bind(a.uuid())
                    .fetch_optional(&mut *conn)
                    .await
                    .map_err(g)?;
                    let (s_spent, s_unconf, r_counted, r_unconf) = row.ok_or(missing)?;
                    (Some((s_spent, s_unconf)), (r_counted, r_unconf), Table::Allowance)
                }
                Counted::Meter(m) => {
                    // A cap's counter covers every call through it or any cap below it.
                    let row: Option<(String, String, String, String)> = sqlx::query_as(
                        "WITH RECURSIVE fam AS (
                             SELECT meter FROM budget.meter WHERE meter = $1
                             UNION ALL SELECT child.meter FROM budget.meter child JOIN fam f ON child.parent = f.meter
                         ),
                         ids AS MATERIALIZED (
                             SELECT array_agg(DISTINCT meter) AS arr FROM fam
                         )
                         SELECT m.spent_micro_usd::text, m.unconfirmed_micro_usd::text,
                                r.counted, r.unconfirmed
                           FROM budget.meter m
                           CROSS JOIN (
                               SELECT coalesce(sum(counted_micro_usd), 0)::text AS counted,
                                      coalesce(sum(unconfirmed_micro_usd), 0)::text AS unconfirmed
                                 FROM budget.reservation_charge rc, ids
                                WHERE rc.meter IS NOT NULL AND rc.meter = ANY(ids.arr)
                           ) r
                          WHERE m.meter = $1",
                    )
                    .bind(m.uuid())
                    .fetch_optional(&mut *conn)
                    .await
                    .map_err(g)?;
                    let (s_spent, s_unconf, r_counted, r_unconf) = row.ok_or(missing)?;
                    (Some((s_spent, s_unconf)), (r_counted, r_unconf), Table::Meter)
                }
                Counted::PayerDay(payer, day) => {
                    let (declared, has_rows, s_spent, s_unconf, r_counted, r_unconf): (
                        bool,
                        bool,
                        String,
                        String,
                        String,
                        String,
                    ) = sqlx::query_as(
                        "SELECT p.payer IS NOT NULL,
                                (d.payer IS NOT NULL OR s.shard_rows > 0) AS has_rows,
                                (coalesce(d.spent_micro_usd, 0::numeric) + s.spent)::text,
                                (coalesce(d.unconfirmed_micro_usd, 0::numeric) + s.unconf)::text,
                                r.counted, r.unconfirmed
                           FROM (SELECT $1::uuid AS payer, $2::date AS day) q
                           LEFT JOIN budget.payer p ON p.payer = q.payer
                           LEFT JOIN budget.payer_day d ON d.payer = q.payer AND d.day = q.day
                           CROSS JOIN (
                               SELECT count(*)::bigint AS shard_rows,
                                      coalesce(sum(spent_micro_usd), 0::numeric) AS spent,
                                      coalesce(sum(unconfirmed_micro_usd), 0::numeric) AS unconf
                                 FROM budget.payer_day_shard
                                WHERE payer = $1 AND day = $2
                           ) s
                           CROSS JOIN (
                               SELECT coalesce(sum(counted_micro_usd), 0)::text AS counted,
                                      coalesce(sum(unconfirmed_micro_usd), 0)::text AS unconfirmed
                                 FROM budget.reservation_charge
                                WHERE payer = $1 AND day = $2
                           ) r",
                    )
                    .bind(payer.uuid())
                    .bind(day.date())
                    .fetch_one(&mut *conn)
                    .await
                    .map_err(g)?;
                    if !declared {
                        return Err(missing);
                    }
                    let stored = has_rows.then_some((s_spent, s_unconf));
                    (stored, (r_counted, r_unconf), Table::PayerDay)
                }
            };
        // A payer-day counter row is created by the payer's first reserve of that day, so a day
        // that recomputes to money counted while no row exists has no stored value to compare:
        // it is not "stored $0". A day with nothing counted and no row is simply consistent.
        let stored = match stored {
            Some(s) => s,
            None if is_zero(&recomputed.0) && is_zero(&recomputed.1) => recomputed.clone(),
            None => return Err(ReadError::Ledger(corrupt(Table::PayerDay))),
        };
        let u = |n: &str| usd_of_numeric(n, table).map_err(ReadError::Ledger);
        let mut drifts = Vec::new();
        for (counter, s, r) in [
            (CounterKind::Counted, &stored.0, &recomputed.0),
            (CounterKind::Unconfirmed, &stored.1, &recomputed.1),
        ] {
            // Equal text is no drift however large; only a drift has to be read as a `Usd`.
            if s != r {
                drifts.push(Drift {
                    counter,
                    stored: u(s)?,
                    recomputed: u(r)?,
                });
            }
        }
        Ok(drifts)
    }

    async fn cost_of_in(&self, ids: &[ReservationId]) -> Result<Vec<Option<Charge>>, LedgerFault> {
        let span = tracing::Span::current();
        let t0 = self.clock.as_ref().map(Clock::now);
        let mut conn = self.conn().await?;
        let mut found: std::collections::HashMap<Uuid, Charge> =
            std::collections::HashMap::with_capacity(ids.len());
        let mut chunks = 0u64;
        for chunk in ids.chunks(10_000) {
            chunks += 1;
            let rows = sqlx::query(
                "SELECT id, charge_kind, amount_micro_usd, held_micro_usd, hold_kind FROM budget.reservation_charge WHERE id = ANY($1)",
            )
            .bind(chunk.iter().map(|i| i.uuid()).collect::<Vec<Uuid>>())
            .fetch_all(&mut *conn)
            .await
            .map_err(|e| fault_of(e, Table::Reservation))?;
            for row in &rows {
                let g = |e: sqlx::Error| fault_of(e, Table::Reservation);
                let id: Uuid = row.try_get("id").map_err(g)?;
                let kind: String = row.try_get("charge_kind").map_err(g)?;
                let amount: i64 = row.try_get("amount_micro_usd").map_err(g)?;
                let held: i64 = row.try_get("held_micro_usd").map_err(g)?;
                let hold_kind: Option<String> = row.try_get("hold_kind").map_err(g)?;
                found.insert(
                    id,
                    charge_of_view(&kind, amount, held, hold_kind.as_deref())?,
                );
            }
        }
        span.record("chunks", chunks);
        if let (Some(clock), Some(t0)) = (self.clock.as_ref(), t0) {
            span.record("exec_ms", since_ms(clock, t0));
        }
        Ok(ids.iter().map(|id| found.get(&id.uuid()).copied()).collect())
    }
}

impl PgLedger {
    async fn today_in(&self, p: AnyPayer) -> Result<Today, ReadError> {
        let mut conn = self.core.acquire().await?;
        let now = self.core.clock.now();
        let day = Day::of(now);
        let row: Option<(String, Option<i64>)> = sqlx::query_as(
            "SELECT day_cap_kind, day_cap_micro_usd FROM budget.payer WHERE payer = $1",
        )
        .bind(p.uuid())
        .fetch_optional(&mut *conn)
        .await
        .map_err(|e| read_fault(e, Table::Payer))?;
        let (kind, micro) = row.ok_or(ReadError::UnknownPayer(p))?;
        let cap: DayCap = cap_of(&kind, micro).ok_or(ReadError::Ledger(corrupt(Table::Payer)))?;
        let buckets = buckets_on(&mut conn, Counted::PayerDay(p, day))
            .await
            .map_err(read_fault_of)?;
        let start = day.date().and_time(chrono::NaiveTime::MIN).and_utc();
        let end = start + chrono::Duration::days(1);
        let (overrun_meters,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM budget.meter m JOIN budget.allowance a ON a.allowance = m.allowance
              WHERE a.payer = $1 AND m.overrun_at >= $2 AND m.overrun_at < $3",
        )
        .bind(p.uuid())
        .bind(start)
        .bind(end)
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| read_fault(e, Table::Meter))?;
        // Read generation (from payer_day) and total ambient_overrun across payer_day + payer_day_shard.
        let (gen, ambient_overrun_text): (i32, String) = sqlx::query_as(
            "SELECT coalesce((SELECT generation FROM budget.payer_day WHERE payer = $1 AND day = $2), 0),
                    (coalesce((SELECT ambient_overrun_micro_usd FROM budget.payer_day WHERE payer = $1 AND day = $2), 0::numeric)
                     + coalesce((SELECT sum(ambient_overrun_micro_usd) FROM budget.payer_day_shard WHERE payer = $1 AND day = $2), 0::numeric))::text",
        )
        .bind(p.uuid())
        .bind(day.date())
        .fetch_one(&mut *conn)
        .await
        .map_err(|e| read_fault(e, Table::PayerDay))?;
        let ambient_overrun =
            usd_of_numeric(&ambient_overrun_text, Table::PayerDay).map_err(ReadError::Ledger)?;
        // gen=0: period covers the whole day, same scan already done.
        // gen>0: sum only the active generation's counted column; no need for the full bucket breakdown.
        let counted_this_period = if gen == 0 {
            buckets.counted()
        } else {
            let (text,): (String,) = sqlx::query_as(
                "SELECT coalesce(sum(counted_micro_usd), 0)::text \
                   FROM budget.reservation_charge WHERE payer = $1 AND day = $2 AND generation = $3",
            )
            .bind(p.uuid())
            .bind(day.date())
            .bind(gen)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| read_fault(e, Table::Reservation))?;
            usd_of_numeric(&text, Table::Reservation).map_err(ReadError::Ledger)?
        };
        let carry: String = sqlx::query_scalar("SELECT budget.outstanding_purchases($1, $2, $3)::text")
            .bind(p.uuid()).bind(day.date()).bind(gen).fetch_one(&mut *conn).await
            .map_err(|e| read_fault(e, Table::Reservation))?;
        let counted_this_period = counted_this_period.checked_add(usd_of_numeric(&carry, Table::Reservation)?)
            .ok_or(LedgerFault::OutOfRange { table: Table::PayerDay.name() })?;
        Ok(Today {
            day,
            buckets,
            counted_this_period,
            cap,
            resets_at: next_utc_reset(now),
            overrun_meters: u64::try_from(overrun_meters)
                .map_err(|_bad| ReadError::Ledger(corrupt(Table::Meter)))?,
            ambient_overrun,
        })
    }
}
