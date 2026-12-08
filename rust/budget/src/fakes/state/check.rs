//! The laws, as panics: a fake looser than the schema is the lie the suite exists to catch.

use super::wallet::Stored;
use super::*;

/// A law that does not hold is a failed check: the one place the fake panics on purpose.
macro_rules! law {
    ($cond:expr, $($msg:tt)+) => {
        if !$cond {
            panic!($($msg)+);
        }
    };
}

impl State {
    /// `overshoot` is the most a call inside a started job may pass the allowance's limit by (the ledger's one
    /// number): L3 holds the allowance up to it and no further, so a law that stayed at the bare limit would call every started job a
    /// violation, and one looser than it would let a job through that the overshoot should have stopped. A nested cap is not given it: its
    /// law stays at the cap, so a started job that passed a run's cap is a violation here.
    pub(crate) fn assert_consistent(&self, overshoot: Usd) {
        if let Err(fault) = self.check(overshoot) {
            panic!("the fake could not read its own state: {fault}");
        }
    }

    fn check(&self, overshoot: Usd) -> Result<(), LedgerFault> {
        let past = Count::from(overshoot.col());
        for (id, m) in &self.meters {
            law!(
                !(m.opened_by == OpenedBy::Named
                    && m.state == MeterState::Sealed(SealReason::Swept)),
                "named work is never swept ({id:?})"
            );
        }
        for r in self.rows.values() {
            let open = r.charge.is_none();
            law!(
                r.settled_at.is_none() == open,
                "L1: settled_at null iff open ({:?})",
                r.id
            );
            law!(
                r.charged.is_none() == (open || r.charge == Some(StoredCharge::Unknown)),
                "charged null iff open or Unknown: an Unknown close states no amount"
            );
            let call_backed = !matches!(
                r.charge,
                None | Some(StoredCharge::Voided | StoredCharge::Replayed)
            );
            law!(
                r.ended.is_some() == call_backed,
                "L19: ended iff call-backed close ({:?})",
                r.id
            );
            let costed = matches!(
                r.charge,
                Some(StoredCharge::Stated | StoredCharge::Unclaimed)
            );
            law!(
                r.listed.is_some() == costed,
                "L20: listed iff cost-bearing close"
            );
            if r.listed == Some(true) {
                law!(
                    r.charged_or_corrupt()? > Usd::ZERO,
                    "a list price is never zero"
                );
            }
            law!(
                r.attempt.is_none() == (r.charge == Some(StoredCharge::Replayed)),
                "attempt null iff replay"
            );
            if r.charge == Some(StoredCharge::Unknown) {
                law!(
                    r.charged.is_none(),
                    "Rule U: an Unknown close is counted at its hold, and states no charge"
                );
            }
            if r.charge == Some(StoredCharge::Voided) {
                law!(r.charged == Some(Usd::ZERO), "a voided row is $0");
            }
            if r.charge != Some(StoredCharge::Replayed) {
                law!(r.held > Usd::ZERO, "a call-backed row holds something");
            }
            law!(
                r.allowance.is_none() == r.meter.is_none(),
                "allowance and meter come together"
            );
        }
        for ((payer, day), d) in &self.payer_days {
            let (c, u) = self.sums(|r| r.payer == *payer && r.day == *day)?;
            law!(d.spent == c, "L2: payer_day.spent = sum(counted)");
            law!(
                d.unconfirmed == u,
                "payer_day.unconfirmed = sum(unconfirmed)"
            );
        }
        for (id, a) in &self.allowances {
            let (c, u) = self.sums(|r| r.allowance == Some(*id))?;
            law!(
                (a.spent, a.unconfirmed) == (c, u),
                "allowance counters = rows"
            );
        }
        for (id, m) in &self.meters {
            let fam = self.family(*id);
            let (c, u) = self.sums(|r| r.meter.is_some_and(|x| fam.contains(&x)))?;
            law!(
                (m.spent, m.unconfirmed) == (c, u),
                "meter counters = rows of its family"
            );
            // L3: counted <= cap + the overrun recorded anywhere in the family. No overshoot: a run's own cap is a hard cap for a started job.
            if let Some(max) = m.max {
                let overrun: Count = fam
                    .iter()
                    .map(|x| self.meter(*x).map(|r| r.overrun_excess))
                    .sum::<Result<Count, _>>()?;
                law!(
                    m.spent <= Count::from(max.col()) + overrun,
                    "L3: meter counted <= max + overrun"
                );
            }
        }
        for (id, a) in &self.allowances {
            let overrun: Count = self
                .meters
                .values()
                .filter(|m| m.allowance == *id)
                .map(|m| m.overrun_excess)
                .sum();
            // Soft allocations are advisory: spending past the target is by design. The
            // counter-to-rows conservation law (above) already holds for every allowance.
            if !a.is_soft {
                law!(
                    a.spent <= a.cap() + past + overrun,
                    "L3: hard allowance counted <= cap + overshoot + overrun ({id:?})"
                );
            }
        }
        self.check_wallets();
        Ok(())
    }

    /// `(counted, unconfirmed)` over the rows matching `pred`.
    fn sums(&self, pred: impl Fn(&Row) -> bool) -> Result<(Count, Count), LedgerFault> {
        let (mut c, mut u): (Count, Count) = (0, 0);
        for r in self.rows.values().filter(|r| pred(r)) {
            c += Count::from(r.counted()?.col());
            u += Count::from(r.unconfirmed().col());
        }
        Ok((c, u))
    }
}

impl State {
    /// The wallet laws, for the suite after every check: the counters are the rows' sums, a bill never passes its line, and
    /// one counter numbers every top-up and line of a payer without a repeat or a gap past `next_seq`.
    pub(super) fn check_wallets(&self) {
        for (p, w) in &self.wallets {
            let (topped_up, billed, held) = self.wallet_sums(*p, w);
            law!(
                (w.topped_up, w.billed, w.held) == (topped_up, billed, held),
                "wallet counters = sums of rows ({p:?})"
            );
            law!(w.topped_up >= 0 && w.billed >= 0 && w.held >= 0 && w.next_seq >= 1, "wallet counters are never negative");
            let mut seqs: Vec<i64> = w.top_ups.iter().map(|t| t.seq).collect();
            seqs.extend(self.lines.values().filter(|l| l.payer == *p).map(|l| l.seq));
            let all = seqs.len();
            seqs.sort_unstable();
            seqs.dedup();
            law!(seqs.len() == all, "one counter numbers every top-up and line: no number repeats ({p:?})");
            law!(
                seqs.iter().all(|s| 1 <= *s && *s < w.next_seq),
                "every number is below next_seq ({p:?})"
            );
            let mut keys: Vec<&str> = w.top_ups.iter().map(|t| t.key.as_str()).collect();
            keys.sort_unstable();
            keys.dedup();
            law!(keys.len() == w.top_ups.len(), "an idempotency key is used once per wallet ({p:?})");
        }
        for (id, l) in &self.lines {
            law!(self.wallets.contains_key(&l.payer), "a line has a wallet ({id:?})");
            if let Stored::Billed { billed, absorbed, .. } = l.stored {
                if !l.actual_cost {
                    law!(billed <= l.amount, "a bill never passes its line ({id:?})");
                } else {
                    // actual-cost lines pass the full share through; the billing path sets absorbed = 0.
                    law!(absorbed == Usd::ZERO, "an actual-cost line absorbs zero ({id:?})");
                }
                law!(
                    absorbed.checked_add(billed).is_some(),
                    "billed plus absorbed is a share ({id:?})"
                );
            }
        }
    }
}
