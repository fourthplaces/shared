//! Reads over the fake's state: one aggregate per call, derived from rows.

use chrono::{DateTime, Utc};

use crate::errors::ReadError;
use crate::ids::AllowanceKey;
use crate::reads::{Ceiling, Counted, Room};

use super::*;

impl State {
    // ---- reads ---------------------------------------------------------------------------------

    pub(super) fn parts_of<'a>(
        rows: impl Iterator<Item = &'a Row>,
    ) -> Result<Buckets, LedgerFault> {
        let mut p = Parts::ZERO;
        let add = |a: &mut Usd, b: Usd| -> Result<(), LedgerFault> {
            *a = a.checked_add(b).ok_or(LedgerFault::OutOfRange { table: Table::Reservation.name() })?;
            Ok(())
        };
        for r in rows {
            p.reservations += 1;
            match r.charge {
                None => {
                    add(&mut p.held, r.held)?;
                    p.held_calls += 1;
                }
                Some(StoredCharge::Unknown) => {
                    add(&mut p.unknown_bound, r.held)?;
                    p.unknown_calls += 1;
                    if r.ended == Some(StoredEnded::Lost) {
                        p.unknown_lost_calls += 1;
                    }
                }
                Some(c @ (StoredCharge::Stated | StoredCharge::Unclaimed)) => {
                    let charged = r.charged_or_corrupt()?;
                    if charged == Usd::ZERO {
                        p.free_calls += 1;
                    } else if c == StoredCharge::Stated {
                        add(&mut p.stated, charged)?;
                        p.stated_calls += 1;
                    } else {
                        add(&mut p.unclaimed, charged)?;
                        p.unclaimed_calls += 1;
                    }
                    if r.listed == Some(true) {
                        p.listed_calls += 1;
                        add(&mut p.listed, charged)?;
                    }
                    if let Some(excess) = charged.checked_sub(r.held) {
                        add(&mut p.overrun, excess)?;
                    }
                }
                Some(StoredCharge::Voided) => p.voided_calls += 1,
                Some(StoredCharge::Replayed) => {
                    add(
                        &mut p.replayed,
                        r.recorded.ok_or_else(|| corrupt(Table::Reservation))?,
                    )?;
                    p.replayed_calls += 1;
                }
            }
        }
        Buckets::from_parts(p).ok_or(LedgerFault::OutOfRange { table: Table::Reservation.name() })
    }

    fn payer_row(&self, p: AnyPayer) -> Result<&PayerRow, ReadError> {
        self.payers.get(&p.uuid()).ok_or(ReadError::UnknownPayer(p))
    }

    pub(crate) fn reservation_ids(&self, meter: MeterId) -> Option<Vec<ReservationId>> {
        self.meters.get(&meter)?;
        let mut rows: Vec<_> = self.family_rows(meter).collect();
        rows.sort_by_key(|row| (row.created_at, row.id));
        Some(rows.into_iter().map(|row| row.id).collect())
    }

    /// A cap and every cap below it, as rows.
    fn family_rows(&self, m: MeterId) -> impl Iterator<Item = &Row> {
        let fam = self.family(m);
        self.rows
            .values()
            .filter(move |r| r.meter.is_some_and(|x| fam.contains(&x)))
    }

    /// `missing` when the row `of` names is not there: a read of an unopened scope is a refusal,
    /// never a zero.
    fn require(&self, of: Counted, missing: ReadError) -> Result<(), ReadError> {
        let there = match of {
            Counted::Meter(m) => self.meters.contains_key(&m),
            Counted::Allowance(a) => self.allowances.contains_key(&a),
            Counted::PayerDay(p, _) => self.payers.contains_key(&p.uuid()),
        };
        if there {
            Ok(())
        } else {
            Err(missing)
        }
    }

    pub(crate) fn spend(&self, of: Counted, missing: ReadError) -> Result<Buckets, ReadError> {
        self.require(of, missing)?;
        let b = match of {
            Counted::Meter(m) => Self::parts_of(self.family_rows(m)),
            Counted::Allowance(a) => {
                Self::parts_of(self.rows.values().filter(|r| r.allowance == Some(a)))
            }
            Counted::PayerDay(payer, day) => {
                Self::parts_of(
                    self.rows
                        .values()
                        .filter(|r| r.payer == payer.uuid() && r.day == day),
                )
            }
        };
        Ok(b?)
    }

    pub(crate) fn spend_each(
        &self,
        caps: &[WorkKey],
    ) -> Result<Vec<(WorkKey, Option<Buckets>)>, LedgerFault> {
        caps.iter()
            .map(|k| {
                let m = k.meter();
                if !self.meters.contains_key(&m) {
                    return Ok((*k, None));
                }
                Ok((*k, Some(Self::parts_of(self.family_rows(m))?)))
            })
            .collect()
    }

    pub(crate) fn admission(&self, of: Counted, missing: ReadError) -> Result<Admission, ReadError> {
        self.require(of, missing)?;
        let (counted, unconfirmed, table) = match of {
            Counted::Allowance(a) => {
                let al = self.allowance_row(a)?;
                (al.spent, al.unconfirmed, Table::Allowance)
            }
            Counted::Meter(m) => {
                let row = self.meter(m)?;
                (row.spent, row.unconfirmed, Table::Meter)
            }
            Counted::PayerDay(payer, day) => {
                let d = self
                    .payer_days
                    .get(&(payer.uuid(), day))
                    .map_or_else(DayCounters::default, Clone::clone);
                let carried = self.outstanding_purchases(payer.uuid(), day, false);
                (d.spent + carried, d.unconfirmed + carried, Table::PayerDay)
            }
        };
        Ok(Admission {
            counted: Ceiling::new(usd_in(counted, table)?),
            unconfirmed: usd_in(unconfirmed, table)?,
        })
    }

    pub(crate) fn room(&self, key: AllowanceKey) -> Result<Room, ReadError> {
        let id = key.allowance();
        self.require(Counted::Allowance(id), ReadError::AllowanceNotOpen(key))?;
        let al = self.allowance_row(id)?;
        Ok(Room {
            cap: usd_in(al.cap(), Table::Grant)?,
            counted: Ceiling::new(usd_in(al.spent, Table::Allowance)?),
        })
    }

    pub(crate) fn today(&self, p: AnyPayer, now: DateTime<Utc>) -> Result<Today, ReadError> {
        let row = self.payer_row(p)?;
        let day = Day::of(now);
        let buckets = Self::parts_of(
            self.rows
                .values()
                .filter(|r| r.payer == p.uuid() && r.day == day),
        )?;
        let overrun_meters = self
            .meters
            .values()
            .filter(|m| {
                self.allowances
                    .get(&m.allowance)
                    .is_some_and(|a| a.payer.uuid() == p.uuid())
            })
            .filter(|m| m.overrun.is_some_and(|(at, _)| Day::of(at) == day))
            .count();
        let ambient_overrun = self
            .payer_days
            .get(&(p.uuid(), day))
            .map_or(0, |d| d.ambient_overrun);
        Ok(Today {
            day,
            buckets,
            counted_this_period: usd_in(Count::from(buckets.counted().col()) + self.outstanding_purchases(p.uuid(), day, true), Table::PayerDay)?,
            cap: row.cap,
            resets_at: next_utc_reset(now),
            overrun_meters: u64::try_from(overrun_meters).unwrap_or(u64::MAX),
            ambient_overrun: usd_in(ambient_overrun, Table::PayerDay)?,
        })
    }

    pub(crate) fn overrun(
        &self,
        m: MeterId,
        missing: ReadError,
    ) -> Result<Option<OverrunRecord>, ReadError> {
        self.require(Counted::Meter(m), missing)?;
        let row = self.meter(m)?;
        match row.overrun {
            Some((at, kind)) => Ok(Some(OverrunRecord {
                at,
                kind,
                excess: usd_in(row.overrun_excess, Table::Meter)?,
            })),
            None => Ok(None),
        }
    }

    pub(crate) fn audit(&self, of: Counted, missing: ReadError) -> Result<Vec<Drift>, ReadError> {
        self.require(of, missing)?;
        let (stored, scope, table): (Option<(Count, Count)>, Vec<&Row>, Table) = match of {
            Counted::Allowance(a) => {
                let al = self.allowance_row(a)?;
                (
                    Some((al.spent, al.unconfirmed)),
                    self.rows
                        .values()
                        .filter(|r| r.allowance == Some(a))
                        .collect(),
                    Table::Allowance,
                )
            }
            Counted::Meter(m) => {
                let row = self.meter(m)?;
                // A cap's counter covers every call through it or any cap below it.
                (
                    Some((row.spent, row.unconfirmed)),
                    self.family_rows(m).collect(),
                    Table::Meter,
                )
            }
            Counted::PayerDay(payer, day) => {
                let d = self.payer_days.get(&(payer.uuid(), day));
                (
                    d.map(|d| (d.spent, d.unconfirmed)),
                    self.rows
                        .values()
                        .filter(|r| r.payer == payer.uuid() && r.day == day)
                        .collect(),
                    Table::PayerDay,
                )
            }
        };
        let mut counted: Count = 0;
        for r in &scope {
            counted += Count::from(r.counted()?.col());
        }
        let unconfirmed: Count = scope
            .iter()
            .map(|r| Count::from(r.unconfirmed().col()))
            .sum();
        // Same rule as the Postgres audit: a payer-day row that does not exist is not "stored $0".
        let stored = match stored {
            Some(s) => s,
            None if (counted, unconfirmed) == (0, 0) => (0, 0),
            None => return Err(ReadError::Ledger(corrupt(Table::PayerDay))),
        };
        let mut drifts = Vec::new();
        for (counter, s, c) in [
            (CounterKind::Counted, stored.0, counted),
            (CounterKind::Unconfirmed, stored.1, unconfirmed),
        ] {
            if s != c {
                drifts.push(Drift {
                    counter,
                    stored: usd_in(s, table)?,
                    recomputed: usd_in(c, table)?,
                });
            }
        }
        Ok(drifts)
    }

    pub(crate) fn cost_of(&self, ids: &[ReservationId]) -> Result<Vec<Option<Charge>>, LedgerFault> {
        ids.iter()
            .map(|id| self.rows.get(id).map(Row::charge_view).transpose())
            .collect()
    }
}
