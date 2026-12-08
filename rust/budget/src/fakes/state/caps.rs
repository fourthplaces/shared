//! Allowances, caps, nested caps, seals and the small admin writes: the fake's `open_allowance`,
//! `open_cap`, `open_nested`, `seal`, `seal_swept`, `create_payer`, `set_day_cap`, `grant` and
//! `record_replay`. Each validates before it writes, so a refusal leaves nothing behind.

use chrono::{DateTime, Utc};

use crate::engine::SealedRead;
use crate::errors::{
    corrupt, AllowanceError, CapConflict, CapError, LifecycleError, NestError, ReplayError, SetupError,
    Table, WorkError,
};
use crate::ids::{AllowanceKey, Cap, IdemKey};
use crate::reads::{Applied, Granted, ReplayTo};

use super::*;

impl State {
    fn open(
        &mut self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
        soft: bool,
    ) -> Result<AllowanceId, AllowanceError> {
        match self.payers.get(&payer.uuid()) {
            Some(p) if p.use_kind == Use::Metered => {}
            _ => return Err(AllowanceError::UnknownPayer(payer)),
        }
        let id = key.allowance();
        if let Some(a) = self.allowances.get(&id) {
            if a.payer != payer {
                return Err(AllowanceError::OwnerMismatch { existing: a.payer });
            }
            if a.is_soft != soft {
                return Err(AllowanceError::ModeConflict { existing_soft: a.is_soft });
            }
            let opening = a
                .grants
                .first()
                .ok_or_else(|| AllowanceError::Ledger(corrupt(Table::Grant)))?
                .add;
            if opening != amount {
                return Err(AllowanceError::NumbersChanged {
                    existing: opening,
                    asked: amount,
                });
            }
            return Ok(id);
        }
        self.allowances.insert(
            id,
            AllowanceRow {
                payer,
                spent: 0,
                unconfirmed: 0,
                is_soft: soft,
                grants: vec![GrantRow {
                    add: amount,
                    key: None,
                }],
            },
        );
        Ok(id)
    }

    pub(crate) fn open_allowance(
        &mut self,
        payer: Payer,
        key: &AllowanceKey,
        cap: Usd,
    ) -> Result<AllowanceId, AllowanceError> {
        self.open(payer, key, cap, false)
    }

    pub(crate) fn open_allocation(
        &mut self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
    ) -> Result<AllowanceId, AllowanceError> {
        self.open(payer, key, amount, true)
    }

    pub(crate) fn open_cap(
        &mut self,
        allowance: AllowanceId,
        key: &WorkKey,
    ) -> Result<MeterId, CapError> {
        let meter = key.meter();
        if let Some(existing) = self.meters.get(&meter) {
            return Err(match existing.state {
                MeterState::Sealed(reason) => CapError::Sealed { reason },
                MeterState::Open => CapError::KeyInUse,
            });
        }
        if !self.allowances.contains_key(&allowance) {
            // What the foreign key would say to an outside writer.
            return Err(CapError::Ledger(LedgerFault::Bug {
                sqlstate: crate::errors::Sqlstate::NotReported,
                table: Some(Table::Meter.name()),
            }));
        }
        self.meters.insert(
            meter,
            MeterRow {
                opened_by: OpenedBy::Callback,
                allowance,
                parent: None,
                depth: 0,
                max: None,
                spent: 0,
                unconfirmed: 0,
                state: MeterState::Open,
                work_key: Some(*key),
                overrun: None,
                overrun_excess: 0,
            },
        );
        Ok(meter)
    }

    pub(crate) fn open_nested(&mut self, parent: MeterId, cap: Usd) -> Result<MeterId, NestError> {
        self.add_child(MeterId::mint(), parent, cap, OpenedBy::Callback)
    }

    pub(crate) fn open_work(
        &mut self,
        allowance: AllowanceId,
        key: &WorkKey,
    ) -> Result<MeterId, WorkError> {
        let meter = key.meter();
        if let Some(existing) = self.meters.get(&meter) {
            if existing.opened_by != OpenedBy::Named {
                return Err(WorkError::HeldByCallback);
            }
            if existing.allowance != allowance {
                return Err(WorkError::OtherOwner);
            }
            return Ok(meter);
        }
        if !self.allowances.contains_key(&allowance) {
            // What the foreign key would say to an outside writer.
            return Err(WorkError::Ledger(corrupt(Table::Meter)));
        }
        self.meters.insert(
            meter,
            MeterRow {
                opened_by: OpenedBy::Named,
                allowance,
                parent: None,
                depth: 0,
                max: None,
                spent: 0,
                unconfirmed: 0,
                state: MeterState::Open,
                work_key: Some(*key),
                overrun: None,
                overrun_excess: 0,
            },
        );
        Ok(meter)
    }

    pub(crate) fn open_named_cap(
        &mut self,
        parent: MeterId,
        key: &WorkKey,
        limit: Usd,
    ) -> Result<MeterId, WorkError> {
        let child = MeterId::of_child(parent, key);
        if let Some(found) = self.meters.get(&child) {
            if found.opened_by != OpenedBy::Named {
                return Err(WorkError::HeldByCallback);
            }
            if found.parent != Some(parent) {
                return Err(WorkError::OtherOwner);
            }
            let existing = found
                .max
                .ok_or_else(|| WorkError::Ledger(corrupt(Table::Meter)))?;
            if existing != limit {
                return Err(WorkError::NumbersChanged {
                    existing,
                    asked: limit,
                });
            }
            return Ok(child);
        }
        self.add_child(child, parent, limit, OpenedBy::Named)
            .map_err(WorkError::of_child)
    }

    fn add_child(
        &mut self,
        child: MeterId,
        parent: MeterId,
        cap: Usd,
        opened_by: OpenedBy,
    ) -> Result<MeterId, NestError> {
        let led = NestError::Ledger;
        let p = self.meter(parent).map_err(led)?;
        let (allowance, depth, parent_max, state) = (p.allowance, p.depth, p.max, p.state);
        if let MeterState::Sealed(reason) = state {
            return Err(NestError::Sealed { reason });
        }
        if depth >= crate::cap::MAX_NEST_DEPTH {
            return Err(NestError::TooDeep);
        }
        let limit = match parent_max {
            Some(m) => m,
            None => usd(self.allowance_row(allowance).map_err(led)?.cap()).map_err(led)?,
        };
        if cap > limit {
            return Err(NestError::ExceedsParent {
                parent: limit,
                asked: cap,
            });
        }
        self.meters.insert(
            child,
            MeterRow {
                opened_by,
                allowance,
                parent: Some(parent),
                depth: depth + 1,
                max: Some(cap),
                spent: 0,
                unconfirmed: 0,
                state: MeterState::Open,
                work_key: None,
                overrun: None,
                overrun_excess: 0,
            },
        );
        Ok(child)
    }

    /// Seals `m` and every meter below it that is still open; a sealed one keeps its FIRST reason.
    fn seal_family(&mut self, m: MeterId, reason: SealReason) -> Result<(), LedgerFault> {
        for id in self.family(m) {
            let row = self.meter_mut(id)?;
            if row.state == MeterState::Open {
                row.state = MeterState::Sealed(reason);
            }
        }
        Ok(())
    }

    /// `seal`: `Finished`, idempotent, and the family `Sum` read in the same critical section.
    pub(crate) fn seal(&mut self, m: MeterId) -> Result<SealedRead, LedgerFault> {
        self.meter(m)?;
        self.seal_family(m, SealReason::Finished)?;
        let fam = self.family(m);
        // As Postgres: a total no `Usd` can say leaves the seal committed.
        Ok(
            match Self::parts_of(
                self.rows
                    .values()
                    .filter(|r| r.meter.is_some_and(|x| fam.contains(&x))),
            ) {
                Ok(b) => SealedRead::Sum(b.sum()),
                Err(f @ LedgerFault::OutOfRange { .. }) => SealedRead::Unsayable(f),
                Err(f) => return Err(f),
            },
        )
    }

    pub(crate) fn seal_swept(&mut self, cap: &WorkKey) -> Result<Applied, LifecycleError> {
        let m = cap.meter();
        let row = self
            .meters
            .get(&m)
            .ok_or(LifecycleError::CapNotOpen(*cap))?;
        if row.parent.is_some() {
            return Err(LifecycleError::CapNotOpen(*cap));
        }
        if row.opened_by != OpenedBy::Callback {
            return Err(LifecycleError::NamedWork(*cap));
        }
        if matches!(row.state, MeterState::Sealed(_)) {
            return Ok(Applied::Already);
        }
        self.seal_family(m, SealReason::Swept)?;
        Ok(Applied::Now)
    }

    pub(crate) fn create_payer(&mut self, p: Payer, cap: DayCap) -> Result<Applied, SetupError> {
        match self.payers.get(&p.uuid()) {
            Some(row) if row.use_kind == Use::Metered && row.cap == cap => Ok(Applied::Already),
            Some(row) => Err(SetupError::CapConflict(CapConflict {
                payer: AnyPayer::Capped(p),
                existing: row.cap,
                asked: cap,
            })),
            None => {
                self.declare_payer(AnyPayer::Capped(p), cap);
                Ok(Applied::Now)
            }
        }
    }

    pub(crate) fn set_day_cap(&mut self, p: AnyPayer, cap: DayCap) -> Result<(), SetupError> {
        match self.payers.get_mut(&p.uuid()) {
            Some(row) => {
                row.cap = cap;
                Ok(())
            }
            None => Err(SetupError::UnknownPayer(p)),
        }
    }

    pub(crate) fn grant(
        &mut self,
        a: &AllowanceKey,
        add: Cap,
        key: IdemKey,
    ) -> Result<Granted, SetupError> {
        let al = self
            .allowances
            .get_mut(&a.allowance())
            .ok_or(SetupError::AllowanceNotOpen(*a))?;
        if let Some(g) = al
            .grants
            .iter()
            .find(|g| g.key.as_deref() == Some(key.as_str()))
        {
            return if g.add == add.usd() {
                Ok(Granted {
                    cap_now: usd(al.cap())?,
                })
            } else {
                let granted = Cap::new(g.add).map_err(|_cause| corrupt(Table::Grant))?;
                Err(SetupError::KeyConflict {
                    allowance: *a,
                    key,
                    granted,
                    asked: add,
                })
            };
        }
        // The schema's `sum(add)::bigint` raises numeric_value_out_of_range here; the fake says the same
        // typed thing instead of panicking inside an iterator sum.
        let fits = al
            .grants
            .iter()
            .try_fold(add.usd().col(), |acc, g| acc.checked_add(g.add.col()));
        if fits.is_none() {
            return Err(SetupError::Ledger(LedgerFault::OutOfRange { table: Table::Grant.name() }));
        }
        al.grants.push(GrantRow {
            add: add.usd(),
            key: Some(key.as_str().to_owned()),
        });
        Ok(Granted {
            cap_now: usd(al.cap())?,
        })
    }

    pub(crate) fn record_replay(
        &mut self,
        id: ReservationId,
        to: ReplayTo,
        recorded: Usd,
        now: DateTime<Utc>,
    ) -> Result<PaidRef, ReplayError> {
        let (payer, meter, allowance) = match to {
            ReplayTo::Cap(key) => {
                let m = key.meter();
                let row = self.meters.get(&m).ok_or(ReplayError::UnknownCap(key))?;
                let a = self.allowance_row(row.allowance)?;
                (a.payer.uuid(), Some(m), Some(row.allowance))
            }
            ReplayTo::Ambient(p) => match self.payers.get(&p.uuid()) {
                Some(r) if r.use_kind == Use::Ambient => (p.uuid(), None, None),
                _ => return Err(ReplayError::UnknownPayer(AnyPayer::Ambient(p))),
            },
        };
        if let Some(row) = self.rows.get(&id) {
            if row.payer != payer || row.allowance != allowance {
                return Err(ReplayError::OtherOwner { reservation: id });
            }
            return match (row.charge, row.recorded) {
                (Some(StoredCharge::Replayed), Some(r)) if r == recorded => Ok(PaidRef::new(id)),
                (Some(StoredCharge::Replayed), Some(r)) => Err(ReplayError::OtherAmount {
                    reservation: id,
                    recorded: r,
                    attempted: recorded,
                }),
                (Some(StoredCharge::Replayed), None) => Err(corrupt(Table::Reservation).into()),
                _ => Err(ReplayError::IsRealCall { reservation: id }),
            };
        }
        self.rows.insert(
            id,
            Row {
                id,
                payer,
                allowance,
                meter,
                day: Day::of(now),
                held: Usd::ZERO,
                hold_kind: None,
                attempt: None,
                charge: Some(StoredCharge::Replayed),
                charged: Some(Usd::ZERO),
                ended: None,
                listed: None,
                recorded: Some(recorded),
                created_at: now,
                settled_at: Some(now),
            },
        );
        Ok(PaidRef::new(id))
    }
}
