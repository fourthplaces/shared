//! The wallet in memory, with the rules of `pg/wallet.rs` and the CHECKs of migrations 0004 and
//! 0010: a fake looser than the schema is the lie the suite exists to catch. Each function is one
//! critical section, as one Postgres transaction is.

use std::collections::BTreeSet;

use crate::errors::{ReadError, Sqlstate, WalletError};
use crate::ids::{Cap, IdemKey, LineId, Reference, UnitId};
use crate::reads::Applied;
#[cfg(feature = "contract-suite")]
use crate::wallet::{Line, SetAside, WalletCounter, WalletDrift, WalletState};
use crate::wallet::{
    Activity, ActivityCursor, ActivityOptions, ActivityPage, Bill, BillOptions, Billing, DailyTotal,
    LineState, TopUp, TopUpKind, ToppedUp, WalletCounters, WalletNow,
};

use super::*;

#[derive(Debug, Clone)]
pub(super) struct TopUpRow {
    pub(super) seq: i64,
    pub(super) amount: Usd,
    kind: TopUpKind,
    reference: Reference,
    pub(super) key: String,
    at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
pub(super) struct WalletRow {
    pub(super) topped_up: Count,
    pub(super) billed: Count,
    pub(super) held: Count,
    pub(super) next_seq: i64,
    pub(super) top_ups: Vec<TopUpRow>,
}

impl WalletRow {
    fn new() -> WalletRow {
        WalletRow {
            topped_up: 0,
            billed: 0,
            held: 0,
            next_seq: 1,
            top_ups: Vec::new(),
        }
    }

    fn now(&self) -> Result<WalletNow, LedgerFault> {
        // The fake ledger has no transfer between wallets (`transfer_credit_in` is on `PgLedger` only, as `set_aside_in` is), so both transfer counters are truly zero here.
        WalletNow::of(WalletCounters { topped_up: self.topped_up, transferred_in: 0, billed: self.billed, transferred_out: 0, held: self.held })
    }
}

/// How a line stands. A shape the table's CHECK would refuse cannot be built: a billed line always carries its bill and its allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stored {
    SetAside,
    Billed {
        allowance_id: AllowanceId,
        billed: Usd,
        absorbed: Usd,
        at: DateTime<Utc>,
    },
    Released {
        at: DateTime<Utc>,
    },
}

#[derive(Debug, Clone)]
pub(super) struct LineRow {
    pub(super) payer: Payer,
    pub(super) seq: i64,
    unit_id: UnitId,
    pub(super) amount: Usd,
    pub(super) actual_cost: bool,
    set_aside_at: DateTime<Utc>,
    pub(super) stored: Stored,
}

impl LineRow {
    /// The one place a stored line becomes a `LineState`, for the activity page and for `lines`, as `line_state_of` is on Postgres.
    fn state(&self) -> LineState {
        match self.stored {
            Stored::SetAside => LineState::SetAside { amount: self.amount },
            Stored::Billed {
                allowance_id,
                billed,
                absorbed,
                at,
            } => LineState::Billed {
                at,
                allowance_id,
                amount: self.amount,
                billed,
                absorbed,
            },
            Stored::Released { at } => LineState::Released {
                at,
                amount: self.amount,
            },
        }
    }
}

/// What Postgres says when a primary key or a CHECK refuses a write: the ledger's own refusal, as a `Bug`.
fn refused(code: &[u8; 5], table: Table) -> LedgerFault {
    LedgerFault::Bug {
        sqlstate: Sqlstate::Code(*code),
        table: Some(table.name()),
    }
}

impl State {
    fn wallet_row(&self, p: Payer) -> Result<&WalletRow, ReadError> {
        match self.wallets.get(&p) {
            Some(w) => Ok(w),
            None if self.payers.contains_key(&p.uuid()) => Err(ReadError::NoWallet(p)),
            None => Err(ReadError::UnknownPayer(AnyPayer::Capped(p))),
        }
    }

    pub(crate) fn open_wallet(&mut self, p: Payer) -> Result<Applied, WalletError> {
        if !self.payers.contains_key(&p.uuid()) {
            return Err(WalletError::UnknownPayer(p));
        }
        match self.wallets.entry(p) {
            std::collections::btree_map::Entry::Occupied(_) => Ok(Applied::Already),
            std::collections::btree_map::Entry::Vacant(slot) => {
                slot.insert(WalletRow::new());
                Ok(Applied::Now)
            }
        }
    }

    pub(crate) fn top_up(
        &mut self,
        p: Payer,
        top_up: &TopUp,
        key: &IdemKey,
        now: DateTime<Utc>,
    ) -> Result<ToppedUp, WalletError> {
        let Some(w) = self.wallets.get_mut(&p) else {
            return Err(WalletError::NoWallet(p));
        };
        if let Some(same) = w.top_ups.iter().find(|t| t.key == key.as_str()) {
            let recorded = TopUp {
                amount: Cap::new(same.amount).map_err(|_cause| corrupt(Table::TopUp))?,
                kind: same.kind,
                reference: same.reference.clone(),
            };
            return Ok(if recorded == *top_up {
                ToppedUp::Already
            } else {
                ToppedUp::KeyConflict {
                    recorded,
                    asked: top_up.clone(),
                }
            });
        }
        let amount = top_up.amount.usd();
        w.topped_up = grow(w.topped_up, Count::from(amount.col()), Table::Wallet)?;
        let seq = w.next_seq;
        w.next_seq += 1;
        w.top_ups.push(TopUpRow {
            seq,
            amount,
            kind: top_up.kind,
            reference: top_up.reference.clone(),
            key: key.as_str().to_owned(),
            at: now,
        });
        Ok(ToppedUp::Now)
    }

    pub(crate) fn wallet(&self, p: Payer) -> Result<WalletNow, ReadError> {
        Ok(self.wallet_row(p)?.now()?)
    }

    /// `set_aside_in` without a transaction to share: the fake has none, so this is the whole set-aside. Crate-private, because a consumer's
    /// tests that need lines to finish use Postgres, as the set-aside itself only exists there.
    #[cfg(feature = "contract-suite")]
    pub(crate) fn set_aside(
        &mut self,
        p: Payer,
        lines: &[Line],
        now: DateTime<Utc>,
    ) -> Result<SetAside, WalletError> {
        let Some(w) = self.wallets.get(&p) else {
            return Ok(SetAside::NoWallet);
        };
        let at_rest = w.now()?;
        if matches!(at_rest.state, WalletState::Closed { .. }) {
            return Ok(SetAside::OutOfMoney(at_rest));
        }
        // Postgres refuses a line id it already holds with the primary key's 23505, and the batch is one statement: all or none.
        let mut ids = BTreeSet::new();
        if lines
            .iter()
            .any(|l| self.lines.contains_key(&l.line_id) || !ids.insert(l.line_id))
        {
            return Err(WalletError::Ledger(refused(b"23505", Table::Line)));
        }
        let Some(w) = self.wallets.get_mut(&p) else {
            return Ok(SetAside::NoWallet);
        };
        let n = i64::try_from(lines.len()).map_err(|_cause| LedgerFault::OutOfRange {
            table: Table::Line.name(),
        })?;
        let first = w.next_seq;
        w.next_seq += n;
        for l in lines {
            w.held = grow(w.held, Count::from(l.amount.col()), Table::Wallet)?;
        }
        for (i, l) in (0_i64..).zip(lines) {
            // the batch's first line takes the highest number
            self.lines.insert(
                l.line_id,
                LineRow {
                    payer: p,
                    seq: first + (n - 1 - i),
                    unit_id: l.unit_id,
                    amount: l.amount,
                    actual_cost: l.actual_cost,
                    set_aside_at: now,
                    stored: Stored::SetAside,
                },
            );
        }
        Ok(SetAside::Now)
    }

    pub(crate) fn bill(
        &mut self,
        f: &BillOptions<'_>,
        now: DateTime<Utc>,
    ) -> Result<Billing, WalletError> {
        let named = || f.parts.iter().map(|(l, _)| *l).chain(f.release.iter().copied());
        let mut seen = BTreeSet::new();
        if let Some(twice) = named().find(|l| !seen.insert(*l)) {
            return Err(WalletError::LineNamedTwice(twice));
        }
        if let Some(lost) = named().find(|l| !self.lines.contains_key(l)) {
            return Err(WalletError::UnknownLine(lost));
        }
        let set_aside = |s: &State, l: LineId| s.lines.get(&l).is_some_and(|r| r.stored == Stored::SetAside);
        if !named().any(|l| set_aside(self, l)) {
            return Ok(Billing::Already);
        }
        let allowance = f.allowance.allowance();
        let open_keys = self.meters.values().any(|m| {
            m.allowance == allowance && m.parent.is_none() && m.state == MeterState::Open
        });
        if open_keys && !f.keys_dead {
            return Ok(Billing::NotYet);
        }
        // The floor is what providers stated plus what was left unclaimed: the same derivation `spend` reads, for an allowance that was
        // never opened too (zero), which `spend` would refuse.
        let mut floor: Count = 0;
        for r in self.rows.values().filter(|r| r.allowance == Some(allowance)) {
            if matches!(r.charge, Some(StoredCharge::Stated | StoredCharge::Unclaimed)) {
                floor = grow(floor, Count::from(r.charged_or_corrupt()?.col()), Table::Reservation)?;
            }
        }
        if floor != Count::from(f.floor.col()) {
            return Ok(Billing::FloorMoved);
        }
        let (mut billed, mut absorbed): (Count, Count) = (0, 0);
        // A line ends once: only the ones still set aside are written, as `WHERE state = 'set_aside'` does.
        let to_bill: Vec<(LineId, Usd)> = f.parts.iter().filter(|(l, _)| set_aside(self, *l)).copied().collect();
        let to_release: Vec<LineId> = f.release.iter().filter(|l| set_aside(self, **l)).copied().collect();
        for (line, share) in &to_bill {
            let Some(row) = self.lines.get_mut(line) else {
                return Err(WalletError::UnknownLine(*line));
            };
            // Mirror the Postgres CASE WHEN l.actual_cost: actual-cost lines charge the full share
            // with zero absorbed; legacy lines cap at the set-aside amount.
            let (bill, extra) = if row.actual_cost {
                (*share, Usd::ZERO)
            } else {
                let b = (*share).min(row.amount);
                let e = share.checked_sub(b).ok_or_else(|| corrupt(Table::Line))?;
                (b, e)
            };
            row.stored = Stored::Billed {
                allowance_id: allowance,
                billed: bill,
                absorbed: extra,
                at: now,
            };
            billed += Count::from(bill.col());
            absorbed += Count::from(extra.col());
            let (payer, amount) = (row.payer, row.amount);
            self.wallet_counters(payer, Count::from(bill.col()), amount)?;
        }
        for line in &to_release {
            let Some(row) = self.lines.get_mut(line) else {
                return Err(WalletError::UnknownLine(*line));
            };
            row.stored = Stored::Released { at: now };
            let (payer, amount) = (row.payer, row.amount);
            self.wallet_counters(payer, 0, amount)?;
        }
        Ok(Billing::Now(Bill {
            billed: usd_in(billed, Table::Line)?,
            absorbed: usd_in(absorbed, Table::Line)?,
        }))
    }

    /// Moves a wallet's counters for one ended line: its bill is added and its amount is no longer held.
    fn wallet_counters(&mut self, p: Payer, billed: Count, amount: Usd) -> Result<(), LedgerFault> {
        let Some(w) = self.wallets.get_mut(&p) else {
            return Err(corrupt(Table::Wallet));
        };
        w.billed = grow(w.billed, billed, Table::Wallet)?;
        w.held = grow(w.held, -Count::from(amount.col()), Table::Wallet)?;
        if w.held < 0 {
            return Err(refused(b"23514", Table::Wallet));
        }
        Ok(())
    }

    pub(crate) fn activity(&self, p: Payer, options: &ActivityOptions) -> Result<ActivityPage, ReadError> {
        let w = self.wallet_row(p)?;
        let mut rows: Vec<(i64, Activity)> = w
            .top_ups
            .iter()
            .map(|t| {
                (
                    t.seq,
                    Activity::TopUp {
                        at: t.at,
                        amount: t.amount,
                        kind: t.kind,
                        reference: t.reference.clone(),
                    },
                )
            })
            .collect();
        for (id, l) in self.lines.iter().filter(|(_, l)| l.payer == p) {
            rows.push((
                l.seq,
                Activity::Line {
                    at: l.set_aside_at,
                    line_id: *id,
                    unit_id: l.unit_id,
                    state: l.state(),
                },
            ));
        }
        rows.sort_by_key(|(seq, _)| std::cmp::Reverse(*seq));
        let below = options.after.map_or(w.next_seq, |c| c.0);
        let mut page: Vec<(i64, Activity)> = rows.into_iter().filter(|(seq, _)| *seq < below).collect();
        let limit = options.limit.get() as usize;
        let more = page.len() > limit;
        page.truncate(limit);
        let next = if more {
            page.last().map(|(seq, _)| ActivityCursor(*seq))
        } else {
            None
        };
        Ok(ActivityPage {
            items: page.into_iter().map(|(_, e)| e).collect(),
            next,
        })
    }

    /// An id of another payer's line is skipped exactly as an id nobody set aside is: Postgres joins on the payer, so neither is a row.
    pub(crate) fn lines(&self, p: Payer, ids: &[LineId]) -> Result<Vec<(LineId, LineState)>, ReadError> {
        self.wallet_row(p)?;
        Ok(ids
            .iter()
            .filter_map(|id| {
                let row = self.lines.get(id).filter(|l| l.payer == p)?;
                Some((*id, row.state()))
            })
            .collect())
    }

    pub(crate) fn daily_totals(
        &self,
        p: Payer,
        last_days: std::num::NonZeroU8,
        now: DateTime<Utc>,
    ) -> Result<Vec<DailyTotal>, ReadError> {
        let w = self.wallet_row(p)?;
        let mut day = Day::of(now);
        let mut out = Vec::new();
        for i in 0..last_days.get() {
            if i > 0 {
                day = day.pred().ok_or_else(|| ReadError::Ledger(corrupt(Table::Line)))?;
            }
            let mut topped_up: Count = 0;
            for t in w.top_ups.iter().filter(|t| Day::of(t.at) == day) {
                topped_up += Count::from(t.amount.col());
            }
            let (mut billed, mut absorbed): (Count, Count) = (0, 0);
            for l in self.lines.values().filter(|l| l.payer == p) {
                if let Stored::Billed {
                    billed: b,
                    absorbed: a,
                    at,
                    ..
                } = l.stored
                {
                    if Day::of(at) == day {
                        billed += Count::from(b.col());
                        absorbed += Count::from(a.col());
                    }
                }
            }
            out.push(DailyTotal {
                day,
                topped_up: usd_in(topped_up, Table::TopUp)?,
                billed: usd_in(billed, Table::Line)?,
                absorbed: usd_in(absorbed, Table::Line)?,
            });
        }
        Ok(out)
    }

    #[cfg(feature = "contract-suite")]
    pub(crate) fn audit_wallet(&self, p: Payer) -> Result<Vec<WalletDrift>, ReadError> {
        let w = self.wallet_row(p)?;
        let (topped_up, billed, held) = self.wallet_sums(p, w);
        let mut drifts = Vec::new();
        for (counter, stored, recomputed) in [
            (WalletCounter::ToppedUp, w.topped_up, topped_up),
            (WalletCounter::Billed, w.billed, billed),
            (WalletCounter::Held, w.held, held),
        ] {
            if stored != recomputed {
                drifts.push(WalletDrift {
                    counter,
                    stored: usd_in(stored, Table::Wallet)?,
                    recomputed: usd_in(recomputed, Table::Wallet)?,
                });
            }
        }
        Ok(drifts)
    }

    /// The three counters recomputed from rows: top-ups, billed lines, lines still set aside.
    pub(super) fn wallet_sums(&self, p: Payer, w: &WalletRow) -> (Count, Count, Count) {
        let topped_up = w.top_ups.iter().map(|t| Count::from(t.amount.col())).sum();
        let (mut billed, mut held): (Count, Count) = (0, 0);
        for l in self.lines.values().filter(|l| l.payer == p) {
            match l.stored {
                Stored::Billed { billed: b, .. } => billed += Count::from(b.col()),
                Stored::SetAside => held += Count::from(l.amount.col()),
                Stored::Released { .. } => {}
            }
        }
        (topped_up, billed, held)
    }
}
