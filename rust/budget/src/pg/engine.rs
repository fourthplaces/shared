//! The Postgres engine: reserve, settle and void are each ONE function call, ONE statement, in
//! its own autocommit (cancel-safe: no lock is ever held across a client await).

use async_trait::async_trait;
use sqlx::postgres::PgRow;
use chrono::NaiveDate;
use sqlx::{Connection, Row};
use tracing::Instrument;

use crate::authority::Authority;
use crate::engine::{
    Actual, Admitted, Attempt, Charged, Delivery, Ended, Engine, Fit, Weighed, NotSent, Replay,
    Reserve, ReserveError, Route, SealedRead, SettleError, Settlement, Ticket, Voided,
};
use crate::errors::{
    corrupt, AllowanceError, CapError, Exhausted, LedgerFault, Limit, Misuse, NestError, Table,
    WorkError,
};
use crate::ids::{
    AllowanceId, AllowanceKey, Day, MeterId, PaidRef, Payer, ReservationId, SealReason, WorkKey,
};
use crate::reads::Charge;
use crate::span::Span;
use crate::usd::{Hold, HoldKind, Usd};

use super::amount::usd_of_numeric;
use super::codes::{
    ChargeKind, EndedCol, ReserveOutcome, SettleOutcome, VerdictOutcome, VoidOutcome,
};
use super::caps::authority_holds;
use super::fault::fault_of;
use super::{since_ms, PgCore};

/// A row's hold: `held` and `hold_kind` are one value (the table's CHECKs make both present on every
/// row that is not a recorded replay), so a half is a corrupt row.
pub(super) fn hold_of(held: Usd, kind: Option<&str>) -> Result<Hold, LedgerFault> {
    let kind = kind
        .and_then(HoldKind::from_col)
        .ok_or_else(|| corrupt(Table::Reservation))?;
    Hold::from_row(held, kind).ok_or_else(|| corrupt(Table::Reservation))
}

fn usd_col(n: i64) -> Result<Usd, LedgerFault> {
    Usd::from_col(n).ok_or_else(|| corrupt(Table::Reservation))
}

fn ended_of(s: Option<&str>) -> Result<Option<Ended>, LedgerFault> {
    s.map(|s| {
        EndedCol::from_col(s)
            .map(EndedCol::ended)
            .ok_or_else(|| corrupt(Table::Reservation))
    })
    .transpose()
}

/// `(ambient, payer, meter)`, as the functions take a route.
fn route_params(route: &Route) -> (bool, Option<uuid::Uuid>, Option<uuid::Uuid>) {
    match route {
        Route::Ambient(p) => (true, Some(p.uuid()), None),
        Route::Cap(m) => (false, None, Some(m.uuid())),
    }
}

fn decode_charge(row: &PgRow) -> Result<(Charge, Option<Ended>, Option<Hold>), LedgerFault> {
    let g = |e: sqlx::Error| fault_of(e, Table::Reservation);
    let charge: Option<String> = row.try_get("o_charge").map_err(g)?;
    let charged: Option<i64> = row.try_get("o_charged").map_err(g)?;
    let held: Option<i64> = row.try_get("o_held").map_err(g)?;
    let recorded: Option<i64> = row.try_get("o_recorded").map_err(g)?;
    let ended: Option<String> = row.try_get("o_ended").map_err(g)?;
    let hold_kind: Option<String> = row.try_get("o_hold_kind").map_err(g)?;
    let need = |n: Option<i64>| {
        n.ok_or_else(|| corrupt(Table::Reservation))
            .and_then(usd_col)
    };
    let charge = charge
        .as_deref()
        .map(|s| ChargeKind::from_col(s).ok_or_else(|| corrupt(Table::Reservation)))
        .transpose()?;
    let c = match charge {
        None => Charge::Held(need(held)?),
        Some(ChargeKind::Stated) => Charge::Stated(need(charged)?),
        Some(ChargeKind::Unknown) => Charge::Unknown {
            bound: hold_of(need(held)?, hold_kind.as_deref())?,
        },
        Some(ChargeKind::Unclaimed) => Charge::Unclaimed(need(charged)?),
        Some(ChargeKind::Voided) => Charge::Voided,
        Some(ChargeKind::Replayed) => Charge::Replayed(need(recorded)?),
        // The view's word for an open row: the table's own `charge` column is NULL there.
        Some(ChargeKind::Held) => return Err(corrupt(Table::Reservation)),
    };
    // A recorded replay was never held; every other row has both halves of its hold (the table's
    // CHECKs), so a half is a corrupt row.
    let hold = match charge {
        Some(ChargeKind::Replayed) => None,
        _ => Some(hold_of(need(held)?, hold_kind.as_deref())?),
    };
    Ok((c, ended_of(ended.as_deref())?, hold))
}

/// A refusal at a limit, from the four columns the decision writes (`reserve` names them `o_*`, `room_for` does not): the one place
/// they become an `Exhausted`, so a reserve and a start check say the same refusal the same way.
fn exhausted_of(
    limit: Option<String>,
    cap: Option<String>,
    spent: Option<String>,
    unconfirmed: Option<String>,
    asked: Usd,
    day: Day,
) -> Result<Exhausted, ReserveError> {
    let led = ReserveError::Ledger;
    let limit = limit
        .as_deref()
        .and_then(Limit::from_col)
        .ok_or_else(|| led(corrupt(Table::Reservation)))?;
    // Which counter was full names the table a total that does not fit belongs to.
    let table = match limit {
        Limit::PayerDay => Table::PayerDay,
        Limit::Allowance => Table::Allowance,
        Limit::Meter | Limit::Overrun => Table::Meter,
    };
    let n = |v: Option<String>| {
        v.ok_or_else(|| corrupt(Table::Reservation))
            .and_then(|t| usd_of_numeric(&t, table))
            .map_err(ReserveError::Ledger)
    };
    let (cap, spent, unconfirmed) = (n(cap)?, n(spent)?, n(unconfirmed)?);
    let settled = spent
        .checked_sub(unconfirmed)
        .ok_or_else(|| led(corrupt(Table::Reservation)))?;
    Ok(Exhausted {
        day,
        limit,
        cap,
        settled,
        unconfirmed,
        asked,
    })
}

fn sealed_of(reason: Option<String>) -> Result<SealReason, ReserveError> {
    reason
        .as_deref()
        .and_then(SealReason::from_col)
        .ok_or_else(|| ReserveError::Ledger(corrupt(Table::Meter)))
}

#[async_trait]
impl Engine for PgCore {
    async fn reserve(
        &self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        attempt: &Attempt,
        weighed: Weighed,
        authority: Option<&Authority>,
    ) -> Result<Reserve, ReserveError> {
        let span = tracing::info_span!(
            Span::Reserve.name(),
            wait_pool_ms = tracing::field::Empty,
            wait_allowance_ms = tracing::field::Empty,
            wait_meter_ms = tracing::field::Empty,
            wait_day_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self
            .reserve_in(id, hold, route, attempt, weighed, authority)
            .instrument(span.clone())
            .await;
        let outcome = match &r {
            Ok(Reserve::Admitted(_)) => "admitted",
            Ok(Reserve::Replayed(_)) => "replayed",
            Ok(Reserve::Exhausted(_)) => "exhausted",
            Ok(Reserve::Sealed(_)) => "sealed",
            Ok(Reserve::NoAuthority(_)) => "no_authority",
            Err(ReserveError::Misuse(_)) => "misuse",
            Err(ReserveError::Ledger(_)) => "fault",
        };
        span.record("outcome", outcome);
        r
    }

    async fn room_for(&self, hold: Hold, route: &Route) -> Result<Fit, ReserveError> {
        let span = tracing::info_span!(
            Span::RoomFor.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self
            .room_for_in(hold, route)
            .instrument(span.clone())
            .await;
        let outcome = match &r {
            Ok(Fit::Room) => "room",
            Ok(Fit::Exhausted(_)) => "exhausted",
            Ok(Fit::Sealed(_)) => "sealed",
            Err(ReserveError::Misuse(_)) => "misuse",
            Err(ReserveError::Ledger(_)) => "fault",
        };
        span.record("outcome", outcome);
        r
    }

    async fn keep_daily_limit_refusal(
        &self,
        meter: MeterId,
        refused: Exhausted,
    ) -> Result<(), LedgerFault> {
        let mut conn = self.acquire().await?;
        sqlx::query(
            "INSERT INTO budget.day_refusal
                 (root_meter, day, cap_micro_usd, settled_micro_usd, unconfirmed_micro_usd, asked_micro_usd)
             VALUES ((budget.meter_chain($1))[1], $2, $3, $4, $5, $6)
             ON CONFLICT (root_meter) DO NOTHING",
        )
        .bind(meter)
        .bind(refused.day.date())
        .bind(refused.cap.col())
        .bind(refused.settled.col())
        .bind(refused.unconfirmed.col())
        .bind(refused.asked.col())
        .execute(&mut *conn)
        .await
        .map_err(|e| fault_of(e, Table::DayRefusal))?;
        Ok(())
    }

    async fn reservation_ids(&self, meter: MeterId) -> Result<Option<Vec<ReservationId>>, LedgerFault> {
        reservation_ids_on(&self.pool, meter).await
    }

    async fn daily_limit_refusal(&self, meter: MeterId) -> Result<Option<Exhausted>, LedgerFault> {
        let g = |e: sqlx::Error| fault_of(e, Table::DayRefusal);
        let mut conn = self.acquire().await?;
        // From the meter, so a root with no refusal is a row with no evidence and a meter that is not there is no row at all.
        let row = sqlx::query(
            "SELECT r.day, r.cap_micro_usd, r.settled_micro_usd, r.unconfirmed_micro_usd, r.asked_micro_usd
               FROM budget.meter m LEFT JOIN budget.day_refusal r ON r.root_meter = m.meter
              WHERE m.meter = (budget.meter_chain($1))[1]",
        )
        .bind(meter)
        .fetch_optional(&mut *conn)
        .await
        .map_err(g)?
        .ok_or_else(|| corrupt(Table::Meter))?;
        let Some(day) = row.try_get::<Option<NaiveDate>, _>("day").map_err(g)? else {
            return Ok(None);
        };
        let usd = |column: &str| {
            let micro: i64 = row.try_get(column).map_err(g)?;
            Usd::from_col(micro).ok_or_else(|| corrupt(Table::DayRefusal))
        };
        Ok(Some(Exhausted {
            day: Day::of_date(day),
            limit: Limit::PayerDay,
            cap: usd("cap_micro_usd")?,
            settled: usd("settled_micro_usd")?,
            unconfirmed: usd("unconfirmed_micro_usd")?,
            asked: usd("asked_micro_usd")?,
        }))
    }

    async fn settle(&self, t: &Ticket, actual: Actual) -> Result<Settlement, SettleError> {
        let span = tracing::info_span!(
            Span::Settle.name(),
            wait_pool_ms = tracing::field::Empty,
            wait_permit_ms = tracing::field::Empty,
            wait_allowance_ms = tracing::field::Empty,
            wait_meter_ms = tracing::field::Empty,
            wait_day_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self.settle_in(t, actual).instrument(span.clone()).await;
        let outcome = match &r {
            Ok(Settlement::Closed { .. }) => "closed",
            Ok(Settlement::Corrected { .. }) => "corrected",
            Ok(Settlement::AlreadyClosed { .. }) => "already",
            Err(SettleError::Ledger(_)) => "fault",
            Err(_) => "conflict",
        };
        span.record("outcome", outcome);
        r
    }

    async fn void(
        &self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        proof: NotSent,
    ) -> Result<Voided, LedgerFault> {
        let span = tracing::info_span!(
            Span::Void.name(),
            wait_pool_ms = tracing::field::Empty,
            wait_permit_ms = tracing::field::Empty,
            wait_allowance_ms = tracing::field::Empty,
            wait_meter_ms = tracing::field::Empty,
            wait_day_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self
            .void_in(id, hold, route, proof)
            .instrument(span.clone())
            .await;
        let outcome = match &r {
            Ok(Voided::Released { .. }) => "released",
            Ok(Voided::Tombstoned) => "tombstoned",
            Ok(Voided::AlreadyClosed) => "already",
            Ok(Voided::NotYours) => "not_yours",
            Err(_) => "fault",
        };
        span.record("outcome", outcome);
        r
    }

    async fn open_allowance(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        cap: Usd,
    ) -> Result<AllowanceId, AllowanceError> {
        let span = tracing::info_span!(
            Span::OpenAllowance.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self
            .open_allowance_in(payer, key, cap)
            .instrument(span.clone())
            .await;
        span.record(
            "outcome",
            match &r {
                Ok(_) => "opened",
                Err(AllowanceError::UnknownPayer(_)) => "unknown_payer",
                Err(AllowanceError::OwnerMismatch { .. }) => "owner_mismatch",
                Err(AllowanceError::NumbersChanged { .. }) => "numbers_changed",
                Err(AllowanceError::ModeConflict { .. }) => "mode_conflict",
                Err(AllowanceError::Ledger(_)) => "fault",
            },
        );
        r
    }

    async fn open_allocation(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
    ) -> Result<AllowanceId, AllowanceError> {
        let span = tracing::info_span!(
            Span::OpenAllowance.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self
            .open_allocation_in(payer, key, amount)
            .instrument(span.clone())
            .await;
        span.record(
            "outcome",
            match &r {
                Ok(_) => "opened",
                Err(AllowanceError::UnknownPayer(_)) => "unknown_payer",
                Err(AllowanceError::OwnerMismatch { .. }) => "owner_mismatch",
                Err(AllowanceError::NumbersChanged { .. }) => "numbers_changed",
                Err(AllowanceError::ModeConflict { .. }) => "mode_conflict",
                Err(AllowanceError::Ledger(_)) => "fault",
            },
        );
        r
    }

    async fn should_wind_down(&self, meter: MeterId) -> Result<bool, LedgerFault> {
        let g = |e: sqlx::Error| fault_of(e, Table::Allowance);
        let mut conn = self.acquire().await?;
        // Committed spend = `spent_micro_usd` minus ONLY open in-flight holds (`charge IS NULL`),
        // so transient reservation spikes never trip an irreversible wind-down while permanent
        // closed `Unknown` charges remain counted toward the soft target (Rule U).
        // The CASE fast-paths avoid scanning `budget.reservation` whenever the allowance is hard,
        // total spend is still below target, or settled spend alone already meets target; in the
        // remaining window, the join uses `meter_allowance_idx` + `reservation_meter_open_idx`
        // (`WHERE charge IS NULL`), scanning only currently open holds.
        let row: Option<(bool,)> = sqlx::query_as(
            "SELECT CASE
                        WHEN NOT a.is_soft THEN FALSE
                        WHEN a.spent_micro_usd < c.max_micro_usd THEN FALSE
                        WHEN (a.spent_micro_usd - a.unconfirmed_micro_usd) >= c.max_micro_usd THEN TRUE
                        ELSE (
                            a.spent_micro_usd - COALESCE((
                                SELECT SUM(r.held_micro_usd)
                                  FROM budget.meter am
                                  JOIN budget.reservation r
                                    ON r.meter = am.meter AND r.charge IS NULL
                                 WHERE am.allowance = a.allowance
                            ), 0::numeric)
                        ) >= c.max_micro_usd
                    END
               FROM budget.allowance a
               JOIN budget.meter m ON m.allowance = a.allowance
               JOIN budget.allowance_cap c ON c.allowance = a.allowance
              WHERE m.meter = $1",
        )
        .bind(meter)
        .fetch_optional(&mut *conn)
        .await
        .map_err(g)?;
        row.map(|(b,)| b).ok_or_else(|| corrupt(Table::Meter))
    }

    async fn open_cap(&self, allowance: AllowanceId, key: &WorkKey) -> Result<MeterId, CapError> {
        let span = tracing::info_span!(
            Span::OpenCap.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self
            .open_cap_pooled(allowance, key)
            .instrument(span.clone())
            .await;
        span.record(
            "outcome",
            match &r {
                Ok(_) => "opened",
                Err(CapError::KeyInUse) => "key_in_use",
                Err(CapError::Sealed { .. }) => "sealed",
                Err(CapError::Ledger(_)) => "fault",
            },
        );
        r
    }

    async fn open_nested(
        &self,
        parent: MeterId,
        cap: Usd,
        authority: Option<&Authority>,
    ) -> Result<MeterId, NestError> {
        let span = tracing::info_span!(
            Span::OpenNested.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self
            .open_nested_in(parent, cap, authority)
            .instrument(span.clone())
            .await;
        span.record(
            "outcome",
            match &r {
                Ok(_) => "opened",
                Err(NestError::NotUnderCap) => "not_under_cap",
                Err(NestError::ExceedsParent { .. }) => "exceeds_parent",
                Err(NestError::TooDeep) => "too_deep",
                Err(NestError::Sealed { .. }) => "sealed",
                Err(NestError::Authority(_)) => "no_authority",
                Err(NestError::Ledger(_)) => "fault",
            },
        );
        r
    }

    async fn open_work(
        &self,
        allowance: AllowanceId,
        key: &WorkKey,
        authority: &Authority,
    ) -> Result<MeterId, WorkError> {
        let span = tracing::info_span!(
            Span::OpenCap.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self
            .open_work_in(allowance, key, authority)
            .instrument(span.clone())
            .await;
        span.record("outcome", work_outcome(&r));
        r
    }

    async fn open_named_cap(
        &self,
        parent: MeterId,
        key: &WorkKey,
        limit: Usd,
        authority: &Authority,
    ) -> Result<MeterId, WorkError> {
        let span = tracing::info_span!(
            Span::OpenNested.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self
            .open_named_cap_in(parent, key, limit, authority)
            .instrument(span.clone())
            .await;
        span.record("outcome", work_outcome(&r));
        r
    }

    async fn close_work(
        &self,
        meter: MeterId,
        authority: &Authority,
    ) -> Result<SealedRead, WorkError> {
        let span = tracing::info_span!(
            Span::Seal.name(),
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self
            .close_work_in(meter, authority)
            .instrument(span.clone())
            .await;
        span.record("outcome", work_outcome(&r));
        r
    }

    async fn seal(&self, meter: MeterId) -> Result<SealedRead, LedgerFault> {
        let span = tracing::info_span!(
            Span::Seal.name(),
            exec_ms = tracing::field::Empty,
            outcome = tracing::field::Empty
        );
        let r = self.seal_in(meter).instrument(span.clone()).await;
        span.record("outcome", if r.is_ok() { "sealed" } else { "fault" });
        r
    }
}

fn work_outcome<T>(r: &Result<T, WorkError>) -> &'static str {
    match r {
        Ok(_) => "ok",
        Err(WorkError::Authority(_)) => "no_authority",
        Err(WorkError::Sealed { .. }) => "sealed",
        Err(WorkError::HeldByCallback) => "held_by_callback",
        Err(WorkError::OtherOwner) => "other_owner",
        Err(WorkError::NumbersChanged { .. }) => "numbers_changed",
        Err(WorkError::ExceedsParent { .. }) => "exceeds_parent",
        Err(WorkError::TooDeep) => "too_deep",
        Err(WorkError::Ledger(_)) => "fault",
    }
}

/// The three lock waits every hot function returns (initialised to 0, never NULL). A column that
/// will not decode is a schema this code does not match: the same fault as any other column.
fn record_waits(row: &PgRow) -> Result<(), sqlx::Error> {
    let span = tracing::Span::current();
    for (col, field) in [
        ("o_wait_allowance_ms", "wait_allowance_ms"),
        ("o_wait_meter_ms", "wait_meter_ms"),
        ("o_wait_day_ms", "wait_day_ms"),
    ] {
        span.record(field, row.try_get::<f64, _>(col)?);
    }
    Ok(())
}

impl PgCore {
    async fn reserve_in(
        &self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        attempt: &Attempt,
        weighed: Weighed,
        authority: Option<&Authority>,
    ) -> Result<Reserve, ReserveError> {
        let t0 = self.clock.now();
        let mut conn = self.acquire().await.map_err(ReserveError::Ledger)?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.clock, t0));
        let (ambient, payer, meter) = route_params(route);
        let t1 = self.clock.now();
        let g = |e: sqlx::Error| ReserveError::Ledger(fault_of(e, Table::Reservation));
        // The three counters come back as text: they are `numeric` and may exceed one `Usd`.
        let reserve = |admission_at| sqlx::query(
            "SELECT o_outcome, o_charge, o_charged, o_held, o_hold_kind, o_ended, o_recorded, o_limit,
                    o_cap::text AS o_cap, o_spent::text AS o_spent, o_unconfirmed::text AS o_unconfirmed,
                    o_sealed_reason, o_wait_allowance_ms, o_wait_meter_ms, o_wait_day_ms
               FROM budget.reserve($1,$2,$3,$4,$5,$6,$7,$8,$9,$10)",
        )
            .bind(id)
            .bind(ambient)
            .bind(payer)
            .bind(meter)
            .bind(hold.amount().col())
            .bind(hold.kind().as_col())
            .bind(NotSent::by_attempt(attempt).attempt())
            .bind(admission_at)
            .bind(self.lock_timeout_ms())
            // How far past a limit this call may go: NULL for a call weighed at the limit itself (and so stopped by an earlier overrun),
            // a number for a call inside a started job.
            .bind(weighed.past().map(Usd::col));
        let (row, admission_at) = if let Some(authority) = authority {
            let mut tx = conn.begin().await.map_err(g)?;
            if let Err(failed) = authority_holds(authority, &mut tx).await {
                return Ok(Reserve::NoAuthority(failed));
            }
            if hold.kind() == HoldKind::Purchase {
                // An outstanding purchase occupies room after midnight too. Take the payer lock
                // before sampling the admission clock so later admissions see the right period.
                sqlx::query("SELECT set_config('lock_timeout', $1, true)")
                    .bind(format!("{}ms", self.lock_timeout_ms())).execute(&mut *tx).await.map_err(g)?;
                sqlx::query("SELECT p.payer FROM budget.meter m JOIN budget.allowance a USING(allowance)
                             JOIN budget.payer p ON p.payer=a.payer WHERE m.meter=$1 FOR NO KEY UPDATE OF p")
                    .bind(meter).execute(&mut *tx).await.map_err(g)?;
            }
            let at = self.clock.now();
            let row = reserve(at).fetch_one(&mut *tx).await.map_err(g)?;
            tx.commit().await.map_err(g)?;
            (row, at)
        } else {
            let at = self.clock.now();
            (reserve(at).fetch_one(&mut *conn).await.map_err(g)?, at)
        };
        tracing::Span::current().record("exec_ms", since_ms(&self.clock, t1));
        record_waits(&row).map_err(g)?;
        let outcome: String = row.try_get("o_outcome").map_err(g)?;
        let led = ReserveError::Ledger;
        let outcome = ReserveOutcome::from_col(&outcome).ok_or_else(|| led(corrupt(Table::Reservation)))?;
        match outcome {
            ReserveOutcome::Admitted => Ok(Reserve::Admitted(Admitted {
                ticket: Ticket {
                    paid_ref: PaidRef::new(id),
                },
                held: hold.amount(),
            })),
            ReserveOutcome::Replayed => {
                let (charge, ended, hold) = decode_charge(&row).map_err(led)?;
                Ok(Reserve::Replayed(Replay {
                    paid_ref: PaidRef::new(id),
                    charge,
                    ended,
                    hold,
                }))
            }
            ReserveOutcome::OwnedElsewhere => Err(ReserveError::Misuse(Misuse::KeyOwnedElsewhere {
                key: id.uuid(),
            })),
            ReserveOutcome::UnknownPayer => Err(ReserveError::Misuse(Misuse::UnknownPayer {
                payer: payer.ok_or_else(|| led(corrupt(Table::Payer)))?,
            })),
            // Budget opens every cap row itself, so a route naming a missing one is the ledger
            // lying (or an outside writer), not a caller's mistake.
            ReserveOutcome::UnknownMeter => Err(led(corrupt(Table::Meter))),
            ReserveOutcome::Sealed => Ok(Reserve::Sealed(sealed_of(
                row.try_get("o_sealed_reason").map_err(g)?,
            )?)),
            ReserveOutcome::Exhausted => Ok(Reserve::Exhausted(exhausted_of(
                row.try_get("o_limit").map_err(g)?,
                row.try_get("o_cap").map_err(g)?,
                row.try_get("o_spent").map_err(g)?,
                row.try_get("o_unconfirmed").map_err(g)?,
                hold.amount(),
                Day::of(admission_at),
            )?)),
        }
    }

    /// One statement, on the same decision `reserve` calls inside its transaction (`budget.room_for` in 0002). Nothing is locked or
    /// written, and no hold is made, so there is nothing to void if the caller goes away.
    async fn room_for_in(&self, hold: Hold, route: &Route) -> Result<Fit, ReserveError> {
        let t0 = self.clock.now();
        let mut conn = self.acquire().await.map_err(ReserveError::Ledger)?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.clock, t0));
        let (ambient, payer, meter) = route_params(route);
        let t1 = self.clock.now();
        let admission_at = self.clock.now();
        let g = |e: sqlx::Error| ReserveError::Ledger(fault_of(e, Table::Reservation));
        // The three counters come back as text: they are `numeric` and may exceed one `Usd`.
        let row = sqlx::query(
            "SELECT outcome, lim, cap::text AS cap, spent::text AS spent, unconfirmed::text AS unconfirmed, sealed_reason
               FROM budget.room_for($1,$2,$3,$4,$5)",
        )
        .bind(ambient)
        .bind(payer)
        .bind(meter)
        .bind(hold.amount().col())
        .bind(admission_at)
        .fetch_one(&mut *conn)
        .await
        .map_err(g)?;
        tracing::Span::current().record("exec_ms", since_ms(&self.clock, t1));
        let led = ReserveError::Ledger;
        let outcome: String = row.try_get("outcome").map_err(g)?;
        let outcome =
            VerdictOutcome::from_col(&outcome).ok_or_else(|| led(corrupt(Table::Reservation)))?;
        match outcome {
            VerdictOutcome::Ok => Ok(Fit::Room),
            VerdictOutcome::Sealed => Ok(Fit::Sealed(sealed_of(
                row.try_get("sealed_reason").map_err(g)?,
            )?)),
            VerdictOutcome::Exhausted => Ok(Fit::Exhausted(exhausted_of(
                row.try_get("lim").map_err(g)?,
                row.try_get("cap").map_err(g)?,
                row.try_get("spent").map_err(g)?,
                row.try_get("unconfirmed").map_err(g)?,
                hold.amount(),
                Day::of(admission_at),
            )?)),
            VerdictOutcome::UnknownPayer => Err(ReserveError::Misuse(Misuse::UnknownPayer {
                payer: payer.ok_or_else(|| led(corrupt(Table::Payer)))?,
            })),
            // As in `reserve`: budget opens every cap row itself, so a missing one is the ledger lying.
            VerdictOutcome::UnknownMeter => Err(led(corrupt(Table::Meter))),
        }
    }

    async fn settle_in(&self, t: &Ticket, actual: Actual) -> Result<Settlement, SettleError> {
        let id = t.paid_ref.id();
        let led = |f| SettleError::Ledger(f);
        let t0 = self.clock.now();
        let permit = self
            .permits
            .acquire()
            .await
            .map_err(|_cause| led(LedgerFault::Unavailable))?;
        tracing::Span::current().record("wait_permit_ms", since_ms(&self.clock, t0));
        let t1 = self.clock.now();
        let mut conn = self.acquire().await.map_err(led)?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.clock, t1));
        // The kinds take disjoint columns: what a kind does not state is NULL, and the SQL refuses
        // a mix, so no stand-in ($0, delivered, ok) can be read as a statement about the call.
        let (kind, cost, listed, delivery, returned, ended) = match actual {
            Actual::Stated {
                cost,
                listed,
                delivery,
                returned,
            } => (
                "stated",
                Some(cost.col()),
                Some(listed),
                Some(match delivery {
                    Delivery::Received => "received",
                    Delivery::Unreceived => "unreceived",
                }),
                Some(EndedCol::of(Ended::Returned(returned)).as_col()),
                None,
            ),
            Actual::Unknown { ended } => (
                "unknown",
                None,
                None,
                None,
                None,
                Some(EndedCol::of(ended).as_col()),
            ),
        };
        let t2 = self.clock.now();
        let row = sqlx::query("SELECT * FROM budget.settle($1,$2,$3,$4,$5,$6,$7,$8,$9)")
            .bind(id)
            .bind(kind)
            .bind(cost)
            .bind(listed)
            .bind(delivery)
            .bind(returned)
            .bind(ended)
            .bind(self.clock.now())
            .bind(self.settle_lock_ms())
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| led(fault_of(e, Table::Reservation)))?;
        drop(permit);
        tracing::Span::current().record("exec_ms", since_ms(&self.clock, t2));
        let g = |e: sqlx::Error| led(fault_of(e, Table::Reservation));
        record_waits(&row).map_err(g)?;
        let outcome: String = row.try_get("o_outcome").map_err(g)?;
        let held: Option<i64> = row.try_get("o_held").map_err(g)?;
        let charged: Option<i64> = row.try_get("o_charged").map_err(g)?;
        let usd = |n: Option<i64>| {
            n.ok_or_else(|| corrupt(Table::Reservation))
                .and_then(usd_col)
                .map_err(led)
        };
        let outcome = SettleOutcome::from_col(&outcome)
            .ok_or_else(|| led(corrupt(Table::Reservation)))?;
        match outcome {
            SettleOutcome::Closed => Ok(Settlement::Closed {
                held: usd(held)?,
                charged: Charged::Amount(usd(charged)?),
            }),
            SettleOutcome::ClosedUnknown => Ok(Settlement::Closed {
                held: usd(held)?,
                charged: Charged::Unknown,
            }),
            SettleOutcome::Corrected => Ok(Settlement::Corrected {
                was_unknown_at: usd(held)?,
                charged: usd(charged)?,
            }),
            SettleOutcome::Already => Ok(Settlement::AlreadyClosed {
                charged: Charged::Amount(usd(charged)?),
            }),
            SettleOutcome::AlreadyUnknown => Ok(Settlement::AlreadyClosed {
                charged: Charged::Unknown,
            }),
            SettleOutcome::Conflict => Err(SettleError::Conflict {
                reservation: id,
                charged: usd(charged)?,
                attempted: actual,
            }),
            SettleOutcome::UnknownReservation => Err(SettleError::UnknownReservation(id)),
        }
    }

    async fn void_in(
        &self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        proof: NotSent,
    ) -> Result<Voided, LedgerFault> {
        let t0 = self.clock.now();
        let permit = self
            .permits
            .acquire()
            .await
            .map_err(|_cause| LedgerFault::Unavailable)?;
        tracing::Span::current().record("wait_permit_ms", since_ms(&self.clock, t0));
        let t1 = self.clock.now();
        let mut conn = self.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.clock, t1));
        let (ambient, payer, meter) = route_params(route);
        let t2 = self.clock.now();
        let row = sqlx::query("SELECT * FROM budget.void($1,$2,$3,$4,$5,$6,$7,$8,$9)")
            .bind(id)
            .bind(ambient)
            .bind(payer)
            .bind(meter)
            .bind(hold.amount().col())
            .bind(hold.kind().as_col())
            .bind(proof.attempt())
            .bind(self.clock.now())
            .bind(self.settle_lock_ms())
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| fault_of(e, Table::Reservation))?;
        drop(permit);
        tracing::Span::current().record("exec_ms", since_ms(&self.clock, t2));
        let g = |e: sqlx::Error| fault_of(e, Table::Reservation);
        record_waits(&row).map_err(g)?;
        let outcome: String = row.try_get("o_outcome").map_err(g)?;
        let held: Option<i64> = row.try_get("o_held").map_err(g)?;
        let outcome =
            VoidOutcome::from_col(&outcome).ok_or_else(|| corrupt(Table::Reservation))?;
        match outcome {
            VoidOutcome::Released => Ok(Voided::Released {
                held: held
                    .ok_or_else(|| corrupt(Table::Reservation))
                    .and_then(usd_col)?,
            }),
            VoidOutcome::Tombstoned => Ok(Voided::Tombstoned),
            VoidOutcome::Already => Ok(Voided::AlreadyClosed),
            VoidOutcome::NotYours => Ok(Voided::NotYours),
        }
    }
}

pub(super) async fn reservation_ids_on(
    pool: &sqlx::PgPool,
    meter: MeterId,
) -> Result<Option<Vec<ReservationId>>, LedgerFault> {
    // Each cap contributes a row even when it has no reservations.
    // A missing family contributes none. Decode IDs through ReservationId's checked SQL type.
    let rows: Vec<Option<ReservationId>> = sqlx::query_scalar(
        "WITH RECURSIVE family AS (
            SELECT meter FROM budget.meter WHERE meter = $1
            UNION ALL SELECT m.meter FROM budget.meter m JOIN family f ON m.parent = f.meter
         ),
         ids AS MATERIALIZED (
            SELECT array_agg(DISTINCT meter) AS arr FROM family
         ),
         res AS (
            SELECT r.id, r.created_at
              FROM budget.reservation r, ids
             WHERE r.meter IS NOT NULL AND r.meter = ANY(ids.arr)
         )
         SELECT res.id
           FROM (SELECT 1 FROM ids WHERE ids.arr IS NOT NULL) present
           LEFT JOIN res ON true
          ORDER BY res.created_at, res.id",
    )
    .bind(meter)
    .fetch_all(pool)
    .await
    .map_err(|error| fault_of(error, Table::Reservation))?;
    Ok((!rows.is_empty()).then(|| rows.into_iter().flatten().collect()))
}
