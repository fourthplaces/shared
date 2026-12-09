//! Sweeps: the app's crash bookkeeping, as critical sections over the fake's state.

use std::collections::BTreeMap;
use std::num::NonZeroU32;
use std::time::Duration;

use chrono::{DateTime, Utc};

use super::*;

impl State {
    fn root_of(&self, m: MeterId) -> Result<MeterId, LedgerFault> {
        let mut at = m;
        while let Some(parent) = self.meter(at)?.parent {
            at = parent;
        }
        Ok(at)
    }

    fn stale_of(&self, root: MeterId) -> Result<Stale, LedgerFault> {
        let row = self.meter(root)?;
        let key = row.work_key.ok_or_else(|| corrupt(Table::Meter))?;
        Ok(Stale {
            key,
            state: row.state,
        })
    }

    pub(crate) fn stale_open_meters(
        &self,
        older_than: Duration,
        page: &Page,
        now: DateTime<Utc>,
    ) -> Result<StaleMeters, crate::errors::ReadError> {
        if let Some(c) = &page.after {
            if c.older_than != older_than {
                return Err(crate::errors::ReadError::CursorMismatch);
            }
        }
        let Some(cutoff) = sweep_cutoff(older_than, now) else {
            return Ok(StaleMeters {
                meters: Vec::new(),
                next: None,
            });
        };
        // One entry per root meter, keyed by its oldest aged open hold.
        let mut oldest: BTreeMap<MeterId, (DateTime<Utc>, Uuid)> = BTreeMap::new();
        for r in self.rows.values() {
            if r.charge.is_none() && r.created_at <= cutoff {
                if let Some(m) = r.meter {
                    let root = self.root_of(m)?;
                    let key = (r.created_at, r.id.uuid());
                    oldest
                        .entry(root)
                        .and_modify(|k| *k = (*k).min(key))
                        .or_insert(key);
                }
            }
        }
        let mut entries: Vec<_> = oldest.into_iter().map(|(m, k)| (k, m)).collect();
        entries.sort();
        let after = page.after.as_ref().map(|c| (c.created_at, c.id));
        let limit = usize::try_from(page.limit.get()).unwrap_or(usize::MAX);
        let mut it = entries
            .into_iter()
            .filter(|(k, _)| after.is_none_or(|a| *k > a));
        let taken: Vec<_> = it.by_ref().take(limit).collect();
        let more = it.next().is_some();
        let next = match (more, taken.last()) {
            (true, Some(((created_at, id), _))) => Some(Cursor {
                older_than,
                created_at: *created_at,
                id: *id,
            }),
            _ => None,
        };
        let meters = taken
            .iter()
            .map(|(_, m)| self.stale_of(*m))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(StaleMeters { meters, next })
    }

    pub(crate) fn close_abandoned(
        &mut self,
        t: Abandon<'_>,
        older_than: Duration,
        limit: NonZeroU32,
        now: DateTime<Utc>,
    ) -> Result<AbandonedSweep, LedgerFault> {
        let Some(cutoff) = sweep_cutoff(older_than, now) else {
            return Ok(AbandonedSweep {
                closed: 0,
                held: Usd::ZERO,
                more: false,
            });
        };
        let mut candidates: Vec<(DateTime<Utc>, ReservationId)> = Vec::new();
        match t {
            Abandon::Caps(caps) => {
                // An unknown cap closes nothing: its family is empty.
                let fam: Vec<MeterId> = caps
                    .iter()
                    .map(WorkKey::meter)
                    .filter(|m| self.meters.contains_key(m))
                    .flat_map(|m| self.family(m))
                    .collect();
                let close_sealed_immediately = older_than.is_zero();
                for r in self.rows.values() {
                    if let Some(m) = r.meter {
                        if r.charge.is_none() && fam.contains(&m) {
                            let is_sealed = self
                                .meters
                                .get(&m)
                                .is_some_and(|meter| matches!(meter.state, MeterState::Sealed(_)));
                            if r.created_at <= cutoff || (close_sealed_immediately && is_sealed) {
                                candidates.push((r.created_at, r.id));
                            }
                        }
                    }
                }
            }
            Abandon::Ambient => {
                for r in self.rows.values() {
                    if r.charge.is_none() && r.created_at <= cutoff && r.meter.is_none() {
                        candidates.push((r.created_at, r.id));
                    }
                }
            }
        }
        candidates.sort();
        candidates.dedup();
        let want = usize::try_from(limit.get()).unwrap_or(usize::MAX);
        candidates.truncate(want);
        // Summed exactly and read as a `Usd` AFTER the closes, as the Postgres statement commits its
        // UPDATE before the total is read back: a total no `Usd` can say is a typed fault, not a wrap.
        let mut held: Count = 0;
        for (_, id) in &candidates {
            let r = self.row_mut(*id)?;
            held += Count::from(r.held.col());
            r.charge = Some(StoredCharge::Unknown);
            r.ended = Some(StoredEnded::Lost);
            r.settled_at = Some(now);
        }
        Ok(AbandonedSweep {
            closed: u64::try_from(candidates.len()).unwrap_or(u64::MAX),
            held: usd(held)?,
            more: candidates.len() == want,
        })
    }
}
