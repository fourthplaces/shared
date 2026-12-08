//! The wallet on Postgres. The one lock is the wallet's own row, `FOR UPDATE`: `set_aside_in`, `top_up` and `bill` all take it, so money
//! left is checked and taken under it and a bill is written under it. A verb that holds it numbers a top-up or a line from `next_seq`
//! in the same transaction, so a rolled-back call hands its numbers back and the page's keyset never skips a row.
//!
//! Every statement here that writes runs after the lock and reads the ledger's clock after the lock too, so for one payer the times
//! down a page never run backwards. That is a courtesy for the reader; the order itself is `seq`.

use std::num::NonZeroU8;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use sqlx::postgres::PgRow;
use sqlx::{Connection, PgConnection, Row};
use tracing::Instrument;
use uuid::Uuid;

use crate::errors::{corrupt, LedgerFault, ReadError, Table, WalletError};
use crate::ids::{AllowanceId, AnyPayer, Cap, Day, IdemKey, LineId, Noun, Payer, Reference, UnitId};
use crate::reads::{Applied, Ceiling, Counted};
use crate::span::Span;
use crate::usd::Usd;
use crate::wallet::{
    BudgetReset, CreditTransfer, SetAside, Bill, DailyTotal, Activity, BillOptions, Billing, Line, LineState,
    ActivityPage, ActivityOptions, ActivityCursor, ToppedUp, TopUp, TopUpKind, TransferDirection,
    TransferReceipt, TransferRefusal, WalletCoverage, WalletCounter, WalletCounters, WalletDrift,
    WalletNow, WalletState, Wallets,
};

use super::amount::{count_of_numeric, usd_of_numeric};
use super::codes::{EntryKind, LineCol};
use super::fault::fault_of;
use super::reads::buckets_on;
use super::{since_ms, PgLedger};

fn wallet_fault(e: sqlx::Error) -> WalletError {
    WalletError::Ledger(fault_of(e, Table::Wallet))
}

fn read_fault(table: Table) -> impl Fn(sqlx::Error) -> ReadError {
    move |e| ReadError::Ledger(fault_of(e, table))
}

/// A wallet's counters from the five columns every authoritative read selects as text (`numeric(38,0)`) under these names: `topped_up`,
/// `transferred_in`, `billed`, `transferred_out`, `held`. `None` when every one is NULL, which is what an outer join to a wallet that is
/// not there gives; some NULL and some not is the ledger lying.
fn counters_in_row(row: &PgRow) -> Result<Option<WalletCounters>, LedgerFault> {
    let get = |name: &str| row.try_get::<Option<String>, _>(name).map_err(|e| fault_of(e, Table::Wallet));
    let parts = [get("topped_up")?, get("transferred_in")?, get("billed")?, get("transferred_out")?, get("held")?];
    if parts.iter().all(Option::is_none) {
        return Ok(None);
    }
    let [Some(topped_up), Some(transferred_in), Some(billed), Some(transferred_out), Some(held)] = parts else {
        return Err(corrupt(Table::Wallet));
    };
    let n = |t: &str| count_of_numeric(t, Table::Wallet);
    Ok(Some(WalletCounters {
        topped_up: n(&topped_up)?,
        transferred_in: n(&transferred_in)?,
        billed: n(&billed)?,
        transferred_out: n(&transferred_out)?,
        held: n(&held)?,
    }))
}

/// The wallet's `WalletNow` from the same columns; `None` when there is no wallet.
fn now_in_row(row: &PgRow) -> Result<Option<WalletNow>, LedgerFault> {
    counters_in_row(row)?.map(WalletNow::of).transpose()
}

/// `Some` of nothing to say when the wallet is there; otherwise the refusal that names why. A payer's wallet cannot exist without the
/// payer (a foreign key), so the two counts say all three cases.
async fn require_wallet(conn: &mut PgConnection, p: Payer) -> Result<(), ReadError> {
    let (declared, wallets): (i64, i64) = sqlx::query_as(
        "SELECT (SELECT count(*) FROM budget.payer WHERE payer = $1),
                (SELECT count(*) FROM budget.wallet WHERE payer = $1)",
    )
    .bind(p)
    .fetch_one(&mut *conn)
    .await
    .map_err(read_fault(Table::Wallet))?;
    match (declared, wallets) {
        (0, _) => Err(ReadError::UnknownPayer(AnyPayer::Capped(p))),
        (_, 0) => Err(ReadError::NoWallet(p)),
        _ => Ok(()),
    }
}

/// The three outcomes the `reset_budget_period` SQL function can return; decoded once here so no
/// string is matched where the value is used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, sqlx::Type)]
#[sqlx(type_name = "text", rename_all = "snake_case")]
enum ResetOutcome {
    Reset,
    PeriodChanged,
    NoLimit,
}

impl PgLedger {
    /// Provide a wallet for a newly registered owner or one imported from an older host.
    /// Existing payers keep their original limits, and existing wallets keep every balance.
    pub async fn ensure_wallet_in(
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        payer: Payer,
        initial_cap: crate::ids::DayCap,
    ) -> Result<(), WalletError> {
        let (kind, amount) = super::cap_cols(initial_cap);
        sqlx::query("INSERT INTO budget.payer(payer,day_cap_kind,day_cap_micro_usd,use_kind,set_at)
                     VALUES($1,$2,$3,$4,now()) ON CONFLICT(payer) DO NOTHING")
            .bind(payer).bind(kind).bind(amount).bind(super::UseKind::Metered.as_col())
            .execute(&mut **tx).await.map_err(wallet_fault)?;
        sqlx::query("INSERT INTO budget.wallet(payer) VALUES($1) ON CONFLICT(payer) DO NOTHING")
            .bind(payer).execute(&mut **tx).await.map_err(wallet_fault)?;
        Ok(())
    }

    /// Reads the payer's wallet and holds its row lock until the caller's transaction ends, the lock `set_aside_in`, `top_up` and `bill`
    /// wait on. For a caller that must decide on what the wallet holds and have it stay so until it commits. `None` when the payer has
    /// no wallet, which holds nothing.
    pub async fn lock_wallet_in(tx: &mut PgConnection, p: Payer) -> Result<Option<WalletNow>, ReadError> {
        let row = sqlx::query(
            "SELECT topped_up::text AS topped_up, transferred_in::text AS transferred_in, billed::text AS billed, transferred_out::text AS transferred_out, held::text AS held
               FROM budget.wallet WHERE payer = $1 FOR UPDATE",
        )
            .bind(p)
            .fetch_optional(tx)
            .await
            .map_err(read_fault(Table::Wallet))?;
        match row {
            None => Ok(None),
            Some(row) => now_in_row(&row).map_err(ReadError::Ledger),
        }
    }

    /// Sets the lines aside in the caller's transaction under the wallet's row lock, so the set-aside and the work it pays for are one
    /// commit: a refusal writes nothing and the caller drops the transaction. The lock is held until the transaction ends. A duplicate
    /// line id is the caller's bug and comes back as the ledger's own key-conflict refusal. `coverage` controls the funding check for
    /// prepaid accounts only: `OpenWallet` requires money left > 0; `FullAmount` requires spare >= the total of all lines. For payers
    /// on a daily budget (any payer that has completed at least one `reset_daily_budget`), both coverage modes are bypassed — the day
    /// cap gates actual spending and the prepaid balance governs display only.
    pub async fn set_aside_in(
        &self,
        tx: &mut PgConnection,
        p: Payer,
        lines: &[Line],
        coverage: WalletCoverage,
    ) -> Result<SetAside, WalletError> {
        let span = tracing::info_span!(Span::SetAsideIn.name(), exec_ms = tracing::field::Empty);
        async move {
            let t0 = self.core.clock.now();
            // Also read day_cap_kind and whether this payer has ever reset (generation > 0).
            // Both are joined under the wallet's FOR UPDATE lock so the admission decision and
            // any held lines written below are one consistent snapshot.  FOR UPDATE OF w leaves
            // the payer row unlocked (cap changes are rare admin ops and are not racing here).
            let row = sqlx::query(
                "SELECT topped_up::text AS topped_up, transferred_in::text AS transferred_in, billed::text AS billed, transferred_out::text AS transferred_out, held::text AS held,
                        p.day_cap_kind = 'limited' AND EXISTS(
                            SELECT 1 FROM budget.payer_day pd
                             WHERE pd.payer = $1 AND pd.generation > 0
                        ) AS daily_budget
                   FROM budget.wallet w
                   JOIN budget.payer p ON p.payer = w.payer
                  WHERE w.payer = $1
                  FOR UPDATE OF w",
            )
            .bind(p)
            .fetch_optional(&mut *tx)
            .await
            .map_err(wallet_fault)?;
            let Some(row) = row else {
                return Ok(SetAside::NoWallet);
            };
            let daily_budget: bool = row.try_get("daily_budget").map_err(wallet_fault)?;
            let mut now = now_in_row(&row)?.ok_or_else(|| corrupt(Table::Wallet))?;
            if daily_budget {
                now.state = WalletState::DailyBudget;
            }
            // Admission decision: one exhaustive match on the effective wallet state.
            // DailyBudget payers are admitted unconditionally; the day cap gates actual spending.
            // Closed always refuses. Open checks the coverage mode.
            match now.state {
                WalletState::DailyBudget => {}
                WalletState::Closed { .. } => return Ok(SetAside::OutOfMoney(now)),
                WalletState::Open { spare } => {
                    if matches!(coverage, WalletCoverage::FullAmount) {
                        // Caller-priced lines: the wallet must hold at least the total requested.
                        let needed: i128 = lines.iter().map(|l| i128::from(l.amount.col())).sum();
                        if i128::from(spare.col()) < needed {
                            return Ok(SetAside::OutOfMoney(now));
                        }
                    }
                    // OpenWallet coverage: spare > 0 is implied by Open; nothing more to check.
                }
            }
            if !lines.is_empty() {
                let n = i64::try_from(lines.len()).map_err(|_cause| {
                    WalletError::Ledger(LedgerFault::OutOfRange {
                        table: Table::Line.name(),
                    })
                })?;
                let at = self.core.clock.now();
                // The numbers are drawn and the held counter raised in one statement under the lock; the batch's first line takes the
                // highest number, so a reader sees the lines top to bottom in the order the caller named them.
                let (first,): (i64,) = sqlx::query_as(
                    "UPDATE budget.wallet
                        SET held = held + (SELECT coalesce(sum(b), 0) FROM unnest($2::bigint[]) AS t(b)), next_seq = next_seq + $3
                      WHERE payer = $1 RETURNING next_seq - $3",
                )
                .bind(p)
                .bind(lines.iter().map(|l| l.amount.col()).collect::<Vec<i64>>())
                .bind(n)
                .fetch_one(&mut *tx)
                .await
                .map_err(wallet_fault)?;
                sqlx::query(
                    "INSERT INTO budget.line (line, payer, seq, unit_id, amount, state, set_aside_at, actual_cost)
                     SELECT t.line, $1, $2 + ($3 - t.ord), t.unit_id, t.amount, 'set_aside', $4, t.actual_cost
                       FROM unnest($5::uuid[], $6::uuid[], $7::bigint[], $8::bool[]) WITH ORDINALITY AS t(line, unit_id, amount, actual_cost, ord)",
                )
                .bind(p)
                .bind(first)
                .bind(n)
                .bind(at)
                .bind(lines.iter().map(|l| l.line_id.uuid()).collect::<Vec<Uuid>>())
                .bind(lines.iter().map(|l| l.unit_id.uuid()).collect::<Vec<Uuid>>())
                .bind(lines.iter().map(|l| l.amount.col()).collect::<Vec<i64>>())
                .bind(lines.iter().map(|l| l.actual_cost).collect::<Vec<bool>>())
                .execute(&mut *tx)
                .await
                .map_err(wallet_fault)?;
            }
            tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t0));
            Ok(SetAside::Now)
        }.instrument(span).await
    }

    /// Restates what an open actual-cost line holds, in the caller's transaction: the counted amount of its closed work (`ceiling`, a zero
    /// is valid). Locks the wallet and writes the line's `closed_work_hold` and `wallet.held` by the signed difference from
    /// the line's effective hold (`coalesce(closed_work_hold, amount)`), so the two stay equal. It may raise the hold above `amount` when
    /// late receipts raise the counted amount. `amount` and every promised figure stay as written. The same ceiling twice changes nothing.
    /// Returns the hold the line now has.
    ///
    /// A payer with no wallet is `NoWallet`. A line that is not there, is another payer's, is not actual-cost or has already ended is
    /// `NoOpenActualCostLine`: nothing is written and the caller drops its transaction.
    pub async fn set_closed_work_hold_in(
        &self,
        tx: &mut PgConnection,
        payer: Payer,
        line: LineId,
        ceiling: Ceiling,
    ) -> Result<Usd, WalletError> {
        let wanted = ceiling.at_most().col();
        // Lock order: wallet first, the same as `bill`.
        let locked: Option<(i32,)> = sqlx::query_as("SELECT 1 FROM budget.wallet WHERE payer = $1 FOR UPDATE")
            .bind(payer)
            .fetch_optional(&mut *tx)
            .await
            .map_err(wallet_fault)?;
        if locked.is_none() {
            return Err(WalletError::NoWallet(payer));
        }
        // The wallet row is already locked above; the line and wallet writes below run under it.
        let row: Option<(i64,)> = sqlx::query_as(
            "SELECT budget.line_hold(l) AS effective_hold
               FROM budget.line l
              WHERE l.line = $1 AND l.payer = $2 AND l.state = 'set_aside' AND l.actual_cost",
        )
        .bind(line.uuid())
        .bind(payer)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| WalletError::Ledger(fault_of(e, Table::Line)))?;
        let Some((effective,)) = row else {
            return Err(WalletError::NoOpenActualCostLine(line));
        };
        if effective != wanted {
            // Both figures are at least zero, so their difference fits an i64.
            let delta = wanted - effective;
            sqlx::query("UPDATE budget.line SET closed_work_hold = $2 WHERE line = $1")
                .bind(line.uuid())
                .bind(wanted)
                .execute(&mut *tx)
                .await
                .map_err(|e| WalletError::Ledger(fault_of(e, Table::Line)))?;
            sqlx::query("UPDATE budget.wallet SET held = held + $2 WHERE payer = $1")
                .bind(payer)
                .bind(delta)
                .execute(&mut *tx)
                .await
                .map_err(wallet_fault)?;
        }
        Ok(ceiling.at_most())
    }

    async fn open_wallet_in(&self, p: Payer) -> Result<Applied, WalletError> {
        let t0 = self.core.clock.now();
        let mut conn = self.core.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.core.clock, t0));
        let t1 = self.core.clock.now();
        // The wallet row needs its payer (a foreign key), and `ON CONFLICT` waits for a concurrent open to commit, so exactly one of
        // two racing opens inserts. The payer is asked in the same statement, so "nobody declared it" is not read as "already open".
        let (inserted, declared): (i64, bool) = sqlx::query_as(
            "WITH ins AS (INSERT INTO budget.wallet (payer) SELECT payer FROM budget.payer WHERE payer = $1
                          ON CONFLICT (payer) DO NOTHING RETURNING payer)
             SELECT (SELECT count(*) FROM ins), EXISTS (SELECT 1 FROM budget.payer WHERE payer = $1)",
        )
        .bind(p)
        .fetch_one(&mut *conn)
        .await
        .map_err(wallet_fault)?;
        tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t1));
        match (declared, inserted) {
            (false, _) => Err(WalletError::UnknownPayer(p)),
            (true, 0) => Ok(Applied::Already),
            (true, _) => Ok(Applied::Now),
        }
    }

    /// Posts a top-up in the caller's transaction under the wallet's row lock, so the money and the caller's own record of why it was
    /// given are one commit. The lock is held until that transaction ends. This is the one statement path that credits a wallet:
    /// `Wallets::top_up` is this in a transaction of its own.
    ///
    /// The time beside the answer is the posting time of the top-up the key names, read back from its row for a new top-up, a replay
    /// and a key conflict alike. Postgres keeps microseconds and the clock may hand in more, so a time taken from the clock would
    /// differ between the first answer and its replay.
    pub async fn top_up_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        p: Payer,
        top_up: TopUp,
        key: IdemKey,
    ) -> Result<(ToppedUp, DateTime<Utc>), WalletError> {
        let locked: Option<(i32,)> =
            sqlx::query_as("SELECT 1 FROM budget.wallet WHERE payer = $1 FOR UPDATE")
                .bind(p)
                .fetch_optional(&mut **tx)
                .await
                .map_err(wallet_fault)?;
        if locked.is_none() {
            return Err(WalletError::NoWallet(p));
        }
        let same: Option<(i64, String, String, DateTime<Utc>)> = sqlx::query_as(
            "SELECT amount, kind, reference, at FROM budget.top_up WHERE payer = $1 AND idempotency_key = $2",
        )
        .bind(p)
        .bind(key.as_str())
        .fetch_optional(&mut **tx)
        .await
        .map_err(wallet_fault)?;
        match same {
            Some((amount, kind, reference, posted_at)) => {
                let bad = || WalletError::Ledger(corrupt(Table::TopUp));
                let recorded = TopUp {
                    amount: Cap::new(Usd::from_col(amount).ok_or_else(bad)?).map_err(|_cause| bad())?,
                    kind: TopUpKind::from_col(&kind).ok_or_else(bad)?,
                    reference: Reference::new(&reference).map_err(|_cause| bad())?,
                };
                if recorded == top_up {
                    Ok((ToppedUp::Already, posted_at))
                } else {
                    Ok((
                        ToppedUp::KeyConflict {
                            recorded,
                            asked: top_up,
                        },
                        posted_at,
                    ))
                }
            }
            None => {
                let at = self.core.clock.now();
                let (seq,): (i64,) = sqlx::query_as(
                    "UPDATE budget.wallet SET topped_up = topped_up + $2, next_seq = next_seq + 1
                      WHERE payer = $1 RETURNING next_seq - 1",
                )
                .bind(p)
                .bind(top_up.amount.usd().col())
                .fetch_one(&mut **tx)
                .await
                .map_err(wallet_fault)?;
                let (posted_at,): (DateTime<Utc>,) = sqlx::query_as(
                    "INSERT INTO budget.top_up (payer, seq, amount, kind, reference, idempotency_key, at)
                     VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING at",
                )
                .bind(p)
                .bind(seq)
                .bind(top_up.amount.usd().col())
                .bind(top_up.kind.as_col())
                .bind(top_up.reference.as_str())
                .bind(key.as_str())
                .bind(at)
                .fetch_one(&mut **tx)
                .await
                .map_err(|e| WalletError::Ledger(fault_of(e, Table::TopUp)))?;
                Ok((ToppedUp::Now, posted_at))
            }
        }
    }

    /// Moves the whole credit of one wallet to another in the caller's transaction, as one receipt. `expected` is the balance the caller
    /// decided to move: the source must hold exactly that, with nothing set aside and no debt, or nothing moves (`SourceChanged`). The
    /// destination may be in debt: the credit pays it down like a top-up would. Itself is refused (`SamePayer`), and so is a destination
    /// whose balance with the credit added Budget cannot state (`DestinationTooLarge`).
    ///
    /// Both wallet rows are locked `FOR UPDATE` in payer order, the order `bill` locks wallets in, and held until the caller's transaction ends.
    /// The two counters, the two numbers each wallet draws from `next_seq` and the receipt are written by ONE statement, so one side cannot
    /// move without the other or without its receipt, and the whole is as atomic as the caller's transaction. The immutable receipt and the
    /// caller closing the source in the same transaction are what stop the portal from transferring twice. Budget itself does not: if the
    /// caller later refills the source, another transfer is permitted. The caller's own rows (who owns the wallets, whether either is
    /// still in use) are the caller's to lock before this call; Budget knows nothing of them.
    pub async fn transfer_credit_in(
        &self,
        tx: &mut sqlx::Transaction<'_, sqlx::Postgres>,
        from: &impl Noun,
        to: &impl Noun,
        expected: Cap,
    ) -> Result<CreditTransfer, WalletError> {
        // The one place a payer is made from a noun here: the receipt's payer and the noun id it keeps cannot come from two inputs.
        let (from_noun_id, to_noun_id) = (from.noun_id(), to.noun_id());
        let (from, to) = (Payer::of(from), Payer::of(to));
        if from == to {
            return Ok(CreditTransfer::Refused(TransferRefusal::SamePayer));
        }
        let rows = sqlx::query(
            "SELECT payer, topped_up::text AS topped_up, transferred_in::text AS transferred_in, billed::text AS billed, transferred_out::text AS transferred_out, held::text AS held
               FROM budget.wallet WHERE payer = ANY($1) ORDER BY payer FOR UPDATE",
        )
            .bind(vec![from.uuid(), to.uuid()])
            .fetch_all(&mut **tx)
            .await
            .map_err(wallet_fault)?;
        let mut source = None;
        let mut destination = None;
        for row in &rows {
            let payer: Payer = row.try_get("payer").map_err(wallet_fault)?;
            let counters = counters_in_row(row)?.ok_or_else(|| corrupt(Table::Wallet))?;
            if payer == from {
                source = Some(counters);
            } else if payer == to {
                destination = Some(counters);
            }
        }
        let Some(source) = source else {
            return Ok(CreditTransfer::Refused(TransferRefusal::NoWallet(from)));
        };
        let Some(destination) = destination else {
            return Ok(CreditTransfer::Refused(TransferRefusal::NoWallet(to)));
        };
        let amount = expected.usd().col();
        if source.held != 0 || source.balance() != i128::from(amount) {
            return Ok(CreditTransfer::Refused(TransferRefusal::SourceChanged(WalletNow::of(source)?)));
        }
        let credited = WalletCounters {
            transferred_in: destination.transferred_in + i128::from(amount),
            ..destination
        };
        match WalletNow::of(credited) {
            Ok(_stated) => {}
            Err(LedgerFault::OutOfRange { .. }) => {
                return Ok(CreditTransfer::Refused(TransferRefusal::DestinationTooLarge(WalletNow::of(destination)?)));
            }
            Err(other) => return Err(other.into()),
        }
        let at = self.core.clock.now();
        let (from_seq, to_seq, posted_at): (i64, i64, DateTime<Utc>) = sqlx::query_as(
            "WITH src AS (UPDATE budget.wallet SET transferred_out = transferred_out + $3, next_seq = next_seq + 1
                           WHERE payer = $1 RETURNING next_seq - 1 AS seq),
                  dst AS (UPDATE budget.wallet SET transferred_in = transferred_in + $3, next_seq = next_seq + 1
                           WHERE payer = $2 RETURNING next_seq - 1 AS seq)
             INSERT INTO budget.credit_transfer (from_payer, from_noun_id, from_seq, to_payer, to_noun_id, to_seq, amount, at)
             SELECT $1, $5, src.seq, $2, $6, dst.seq, $3, $4 FROM src, dst
             RETURNING from_seq, to_seq, at",
        )
        .bind(from)
        .bind(to)
        .bind(amount)
        .bind(at)
        .bind(from_noun_id)
        .bind(to_noun_id)
        .fetch_one(&mut **tx)
        .await
        .map_err(|e| WalletError::Ledger(fault_of(e, Table::CreditTransfer)))?;
        let seq = |n: i64| u64::try_from(n).map_err(|_cause| WalletError::Ledger(corrupt(Table::CreditTransfer)));
        Ok(CreditTransfer::Moved(TransferReceipt {
            from,
            from_seq: seq(from_seq)?,
            to,
            to_seq: seq(to_seq)?,
            amount: expected.usd(),
            at: posted_at,
        }))
    }

    async fn wallet_in(&self, p: Payer) -> Result<WalletNow, ReadError> {
        let t0 = self.core.clock.now();
        let mut conn = self.core.acquire().await?;
        // One statement: payer existence, wallet counters, and daily-budget flag in one snapshot.
        // daily_budget is true if this payer has ever reset (generation > 0 on any payer_day row).
        let row = sqlx::query(
            "SELECT p.payer IS NOT NULL AS declared,
                    w.topped_up::text AS topped_up, w.transferred_in::text AS transferred_in, w.billed::text AS billed,
                    w.transferred_out::text AS transferred_out, w.held::text AS held,
                    -- DailyBudget requires a finite cap AND at least one past reset.  An unmetered
                    -- payer who once had a limit (generation > 0 rows remain) must not inherit it.
                    -- COALESCE to false when p is not found (LEFT JOIN returns NULL).
                    COALESCE(p.day_cap_kind = 'limited' AND EXISTS(
                        SELECT 1 FROM budget.payer_day pd
                         WHERE pd.payer = q.payer AND pd.generation > 0
                    ), false) AS daily_budget
               FROM (SELECT $1::uuid AS payer) q
               LEFT JOIN budget.payer p ON p.payer = q.payer
               LEFT JOIN budget.wallet w ON w.payer = q.payer",
        )
        .bind(p)
        .fetch_one(&mut *conn)
        .await
        .map_err(read_fault(Table::Wallet))?;
        tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t0));
        let read = read_fault(Table::Wallet);
        let declared: bool = row.try_get("declared").map_err(&read)?;
        let daily_budget: bool = row.try_get("daily_budget").map_err(&read)?;
        if !declared {
            return Err(ReadError::UnknownPayer(AnyPayer::Capped(p)));
        }
        match now_in_row(&row)? {
            None => Err(ReadError::NoWallet(p)),
            Some(mut now) => {
                if daily_budget {
                    now.state = WalletState::DailyBudget;
                }
                Ok(now)
            }
        }
    }

    async fn bill_in(&self, f: BillOptions<'_>) -> Result<Billing, WalletError> {
        let t0 = self.core.clock.now();
        let named: Vec<Uuid> = f
            .parts
            .iter()
            .map(|(line, _)| line.uuid())
            .chain(f.release.iter().map(|line| line.uuid()))
            .collect();
        let mut seen = std::collections::BTreeSet::new();
        let again = f
            .parts
            .iter()
            .map(|(line, _)| *line)
            .chain(f.release.iter().copied())
            .find(|line| !seen.insert(line.uuid()));
        if let Some(line) = again {
            return Err(WalletError::LineNamedTwice(line));
        }
        let mut conn = self.core.acquire().await?;
        tracing::Span::current().record("wait_pool_ms", since_ms(&self.core.clock, t0));
        let t1 = self.core.clock.now();
        let mut tx = conn.begin().await.map_err(wallet_fault)?;
        let line_err = |e: sqlx::Error| WalletError::Ledger(fault_of(e, Table::Line));
        // Step 0: a line nobody set aside is a bug in the caller. A line's payer never changes and a line is never deleted, so this
        // unlocked read can be used to choose which wallets to lock.
        let found: Vec<(Uuid, Uuid)> =
            sqlx::query_as("SELECT line, payer FROM budget.line WHERE line = ANY($1)")
                .bind(&named)
                .fetch_all(&mut *tx)
                .await
                .map_err(line_err)?;
        let known: std::collections::BTreeSet<Uuid> = found.iter().map(|(line, _)| *line).collect();
        let lost = f
            .parts
            .iter()
            .map(|(line, _)| *line)
            .chain(f.release.iter().copied())
            .find(|line| !known.contains(&line.uuid()));
        if let Some(line) = lost {
            return Err(WalletError::UnknownLine(line));
        }
        // Wallets are locked in payer order, so two bills that share wallets cannot each hold one and wait for the other. The
        // locking clause sits above the sort, so rows are locked in the order they are sorted.
        let payers: Vec<Uuid> = found.iter().map(|(_, payer)| *payer).collect();
        sqlx::query("SELECT payer FROM budget.wallet WHERE payer = ANY($1) ORDER BY payer FOR UPDATE")
            .bind(&payers)
            .fetch_all(&mut *tx)
            .await
            .map_err(wallet_fault)?;
        // Step 1 reads the lines again, now that nothing can change them: every line the bill names already ended means it ran.
        let (still_set_aside,): (i64,) = sqlx::query_as(
            "SELECT count(*) FROM budget.line WHERE line = ANY($1) AND state = 'set_aside'",
        )
        .bind(&named)
        .fetch_one(&mut *tx)
        .await
        .map_err(line_err)?;
        if still_set_aside == 0 {
            return Ok(Billing::Already);
        }
        // Step 2: a work key of the allowance that may still be spending. The caller says whether it can be, because only the caller
        // knows how long an attempt may live; budget compares no time.
        let allowance = f.allowance.allowance();
        let (open_keys,): (bool,) = sqlx::query_as(
            "SELECT EXISTS (SELECT 1 FROM budget.meter WHERE allowance = $1 AND parent IS NULL AND state = 'open')",
        )
        .bind(allowance)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| WalletError::Ledger(fault_of(e, Table::Meter)))?;
        if open_keys && !f.keys_dead {
            return Ok(Billing::NotYet);
        }
        // Step 3: the floor, from the one derivation of a charge. The sum is not compared, because a call lost in a crash keeps it open
        // for good, while its floor is a figure that can be.
        let floor = buckets_on(&mut tx, Counted::Allowance(allowance)).await?;
        if floor.sum().bounds().0.at_least() != f.floor {
            return Ok(Billing::FloorMoved);
        }
        // Step 4: one statement writes the bills, the releases and the counters, so they land together. A line ends once (`state =
        // 'set_aside'`); a bill is the share, never past the line, and what is past it is written down as absorbed.
        let at = self.core.clock.now();
        let shares: Vec<i64> = f.parts.iter().map(|(_, share)| share.col()).collect();
        let (billed, absorbed): (String, String) = sqlx::query_as(
            "WITH parts AS (
                 UPDATE budget.line l
                    SET state    = 'billed',
                        billed   = CASE WHEN l.actual_cost THEN t.share ELSE LEAST(t.share, l.amount) END,
                        absorbed = CASE WHEN l.actual_cost THEN 0       ELSE t.share - LEAST(t.share, l.amount) END,
                        allowance_id = $2, ended_at = $3
                   FROM unnest($1::uuid[], $4::bigint[]) AS t(line, share)
                  WHERE l.line = t.line AND l.state = 'set_aside'
                 RETURNING l.payer, budget.line_hold(l) AS hold, l.billed, l.absorbed),
             released AS (
                 UPDATE budget.line l SET state = 'released', ended_at = $3
                  WHERE l.line = ANY($5::uuid[]) AND l.state = 'set_aside'
                 RETURNING l.payer, budget.line_hold(l) AS hold),
             moved AS (
                 SELECT payer, sum(billed) AS billed, sum(hold) AS held
                   FROM (SELECT payer, billed, hold FROM parts UNION ALL SELECT payer, 0, hold FROM released) x
                  GROUP BY payer),
             counters AS (
                 UPDATE budget.wallet w SET billed = w.billed + m.billed, held = w.held - m.held
                   FROM moved m WHERE w.payer = m.payer)
             SELECT (SELECT coalesce(sum(billed), 0)::text FROM parts), (SELECT coalesce(sum(absorbed), 0)::text FROM parts)",
        )
        .bind(f.parts.iter().map(|(line, _)| line.uuid()).collect::<Vec<Uuid>>())
        .bind(allowance)
        .bind(at)
        .bind(shares)
        .bind(f.release.iter().map(|line| line.uuid()).collect::<Vec<Uuid>>())
        .fetch_one(&mut *tx)
        .await
        .map_err(line_err)?;
        let bill = Bill {
            billed: usd_of_numeric(&billed, Table::Line)?,
            absorbed: usd_of_numeric(&absorbed, Table::Line)?,
        };
        tx.commit().await.map_err(wallet_fault)?;
        tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t1));
        Ok(Billing::Now(bill))
    }

    async fn activity_in(&self, p: Payer, options: ActivityOptions) -> Result<ActivityPage, ReadError> {
        let t0 = self.core.clock.now();
        let mut conn = self.core.acquire().await?;
        require_wallet(&mut conn, p).await?;
        let limit = i64::from(options.limit.get());
        // Two index scans, each stopped after `limit + 1` rows, then merged: the page costs the same at ten lines and at a hundred
        // thousand. The first page starts below the wallet's own next number, so "no cursor" is no branch (`$2 IS NULL OR ..` would
        // read from the top of the index down to the cursor under a cached generic plan). The one row more says whether `next` exists.
        // A transfer is one receipt row read twice, once from each wallet's own number (`from_seq`, `to_seq`), so each arm stops at its own
        // index after `limit + 1` rows like the other two.
        let rows = sqlx::query(
            "(SELECT l.seq, 'line' AS kind, l.set_aside_at AS at, l.line, l.unit_id, l.state,
                     CASE WHEN l.state = 'set_aside' THEN budget.line_hold(l) ELSE l.amount END AS line_amount,
                     l.billed, l.absorbed, l.allowance_id, l.ended_at,
                     NULL::bigint AS amount, NULL::text AS top_up_kind, NULL::text AS reference, NULL::uuid AS other_payer, NULL::uuid AS other_noun_id
                FROM budget.line l
               WHERE l.payer = $1 AND l.seq < coalesce($2::bigint, (SELECT next_seq FROM budget.wallet WHERE payer = $1))
               ORDER BY l.seq DESC LIMIT $3)
             UNION ALL
             (SELECT seq, 'top_up', at, NULL::uuid, NULL::uuid, NULL::text, NULL::bigint, NULL::bigint, NULL::bigint, NULL::uuid, NULL::timestamptz,
                     amount, kind, reference, NULL::uuid, NULL::uuid
                FROM budget.top_up
               WHERE payer = $1 AND seq < coalesce($2::bigint, (SELECT next_seq FROM budget.wallet WHERE payer = $1))
               ORDER BY seq DESC LIMIT $3)
             UNION ALL
             (SELECT from_seq, 'transfer_out', at, NULL::uuid, NULL::uuid, NULL::text, NULL::bigint, NULL::bigint, NULL::bigint, NULL::uuid, NULL::timestamptz,
                     amount, NULL::text, NULL::text, to_payer, to_noun_id
                FROM budget.credit_transfer
               WHERE from_payer = $1 AND from_seq < coalesce($2::bigint, (SELECT next_seq FROM budget.wallet WHERE payer = $1))
               ORDER BY from_seq DESC LIMIT $3)
             UNION ALL
             (SELECT to_seq, 'transfer_in', at, NULL::uuid, NULL::uuid, NULL::text, NULL::bigint, NULL::bigint, NULL::bigint, NULL::uuid, NULL::timestamptz,
                     amount, NULL::text, NULL::text, from_payer, from_noun_id
                FROM budget.credit_transfer
               WHERE to_payer = $1 AND to_seq < coalesce($2::bigint, (SELECT next_seq FROM budget.wallet WHERE payer = $1))
               ORDER BY to_seq DESC LIMIT $3)
             ORDER BY seq DESC LIMIT $3",
        )
        .bind(p)
        .bind(options.after.map(|c| c.0))
        .bind(limit + 1)
        .fetch_all(&mut *conn)
        .await
        .map_err(read_fault(Table::Line))?;
        tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t0));
        let more = rows.len() > options.limit.get() as usize;
        let mut items = Vec::with_capacity(rows.len());
        let mut last = None;
        for row in rows.iter().take(options.limit.get() as usize) {
            let (seq, item) = activity_of(row)?;
            last = Some(seq);
            items.push(item);
        }
        Ok(ActivityPage {
            items,
            next: if more { last.map(ActivityCursor) } else { None },
        })
    }

    async fn lines_in(&self, p: Payer, ids: &[LineId]) -> Result<Vec<(LineId, LineState)>, ReadError> {
        let t0 = self.core.clock.now();
        let mut conn = self.core.acquire().await?;
        require_wallet(&mut conn, p).await?;
        // The join is to the asked ids, not `line = ANY($2)`, so the order the caller asked in is the order of the rows. The payer is in
        // the join's condition, so another payer's line is a row that is not there and not a row that is refused.
        let rows = sqlx::query(
            "SELECT t.line, l.state,
                    CASE WHEN l.state = 'set_aside' THEN budget.line_hold(l) ELSE l.amount END AS line_amount,
                    l.billed, l.absorbed, l.allowance_id, l.ended_at
               FROM unnest($2::uuid[]) WITH ORDINALITY AS t(line, ord)
               JOIN budget.line l ON l.line = t.line AND l.payer = $1
              ORDER BY t.ord",
        )
        .bind(p)
        .bind(ids.iter().map(|id| id.uuid()).collect::<Vec<Uuid>>())
        .fetch_all(&mut *conn)
        .await
        .map_err(read_fault(Table::Line))?;
        tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t0));
        rows.iter()
            .map(|row| {
                let line_id: LineId = row.try_get("line").map_err(read_fault(Table::Line))?;
                Ok((line_id, line_state_of(row)?))
            })
            .collect()
    }

    async fn daily_totals_in(
        &self,
        p: Payer,
        last_days: NonZeroU8,
    ) -> Result<Vec<DailyTotal>, ReadError> {
        let t0 = self.core.clock.now();
        let mut conn = self.core.acquire().await?;
        require_wallet(&mut conn, p).await?;
        // The ledger's clock names today and is handed in as a date, so the statement reads no clock of its own. The label is cut at
        // UTC explicitly: casting a `timestamptz` to a date reads the SESSION's time zone, which a server that was not set to UTC
        // would move.
        let rows: Vec<(chrono::NaiveDate, String, String, String)> = sqlx::query_as(
            "SELECT (d AT TIME ZONE 'UTC')::date AS day,
                    coalesce(t.topped_up, 0)::text, coalesce(l.billed, 0)::text, coalesce(l.absorbed, 0)::text
               FROM generate_series(($2::date::timestamp - ($3::int - 1) * interval '24 hours') AT TIME ZONE 'UTC',
                                    $2::date::timestamp AT TIME ZONE 'UTC', interval '24 hours') AS d
               LEFT JOIN LATERAL (SELECT sum(amount) AS topped_up FROM budget.top_up
                                   WHERE payer = $1 AND at >= d AND at < d + interval '24 hours') t ON true
               LEFT JOIN LATERAL (SELECT sum(billed) AS billed, sum(absorbed) AS absorbed FROM budget.line
                                   WHERE payer = $1 AND state = 'billed' AND ended_at >= d AND ended_at < d + interval '24 hours') l ON true
              ORDER BY d DESC",
        )
        .bind(p)
        .bind(Day::of(self.core.clock.now()).date())
        .bind(i32::from(last_days.get()))
        .fetch_all(&mut *conn)
        .await
        .map_err(read_fault(Table::Line))?;
        tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t0));
        rows.into_iter()
            .map(|(day, topped_up, billed, absorbed)| {
                let u = |t: &str, table: Table| usd_of_numeric(t, table).map_err(ReadError::Ledger);
                Ok(DailyTotal {
                    day: Day::of_date(day),
                    topped_up: u(&topped_up, Table::TopUp)?,
                    billed: u(&billed, Table::Line)?,
                    absorbed: u(&absorbed, Table::Line)?,
                })
            })
            .collect()
    }

    async fn audit_wallet_in(&self, p: Payer) -> Result<Vec<WalletDrift>, ReadError> {
        let t0 = self.core.clock.now();
        let mut conn = self.core.acquire().await?;
        // One statement, so the counters and the sums are one snapshot: read apart, a `set_aside_in` committing between them would
        // report drift that is not there.
        let read = read_fault(Table::Wallet);
        let row = sqlx::query(
            "SELECT p.payer IS NOT NULL AS declared, w.payer IS NOT NULL AS has_wallet,
                    w.topped_up::text AS stored_topped,           (SELECT coalesce(sum(amount), 0)::text FROM budget.top_up WHERE payer = q.payer) AS summed_topped,
                    w.transferred_in::text AS stored_in,          (SELECT coalesce(sum(amount), 0)::text FROM budget.credit_transfer WHERE to_payer = q.payer) AS summed_in,
                    w.billed::text AS stored_billed,              (SELECT coalesce(sum(billed), 0)::text FROM budget.line WHERE payer = q.payer) AS summed_billed,
                    w.transferred_out::text AS stored_out,        (SELECT coalesce(sum(amount), 0)::text FROM budget.credit_transfer WHERE from_payer = q.payer) AS summed_out,
                    w.held::text AS stored_held,                  (SELECT coalesce(sum(budget.line_hold(l)), 0)::text FROM budget.line l WHERE l.payer = q.payer AND l.state = 'set_aside') AS summed_held
               FROM (SELECT $1::uuid AS payer) q
               LEFT JOIN budget.payer p ON p.payer = q.payer
               LEFT JOIN budget.wallet w ON w.payer = q.payer",
        )
        .bind(p)
        .fetch_one(&mut *conn)
        .await
        .map_err(&read)?;
        tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t0));
        let declared: bool = row.try_get("declared").map_err(&read)?;
        let has_wallet: bool = row.try_get("has_wallet").map_err(&read)?;
        if !declared {
            return Err(ReadError::UnknownPayer(AnyPayer::Capped(p)));
        }
        if !has_wallet {
            return Err(ReadError::NoWallet(p));
        }
        // The wallet is there, so a missing counter or sum is the ledger lying.
        let text = |name: &str| -> Result<String, ReadError> {
            row.try_get::<Option<String>, _>(name).map_err(&read)?.ok_or_else(|| ReadError::Ledger(corrupt(Table::Wallet)))
        };
        let mut drifts = Vec::new();
        for (counter, stored, recomputed) in [
            (WalletCounter::ToppedUp, text("stored_topped")?, text("summed_topped")?),
            (WalletCounter::TransferredIn, text("stored_in")?, text("summed_in")?),
            (WalletCounter::Billed, text("stored_billed")?, text("summed_billed")?),
            (WalletCounter::TransferredOut, text("stored_out")?, text("summed_out")?),
            (WalletCounter::Held, text("stored_held")?, text("summed_held")?),
        ] {
            // Equal text is no drift however large; only a drift has to be read as a `Usd`.
            if stored != recomputed {
                let u = |t: &str| usd_of_numeric(t, Table::Wallet).map_err(ReadError::Ledger);
                drifts.push(WalletDrift {
                    counter,
                    stored: u(&stored)?,
                    recomputed: u(&recomputed)?,
                });
            }
        }
        Ok(drifts)
    }

    /// The opaque period token (`"{date}|{generation}"`) for today's active budget period,
    /// or `None` if the payer has no positive finite daily cap or is not found.
    pub async fn daily_budget_period(&self, p: Payer) -> Result<Option<String>, WalletError> {
        let span = tracing::info_span!(Span::DailyBudgetPeriod.name(), exec_ms = tracing::field::Empty);
        async {
            let t0 = self.core.clock.now();
            let mut conn = self.core.acquire().await?;
            let today = Day::of(self.core.clock.now());
            // Only a payer with a positive finite cap is eligible; absent, unmetered, and zero-cap
            // payers all share one outcome: no period token.
            let row: Option<(i32,)> = sqlx::query_as(
                "SELECT COALESCE(
                    (SELECT generation FROM budget.payer_day WHERE payer = $1 AND day = $2),
                    0
                 )
                   FROM budget.payer p
                  WHERE p.payer = $1
                    AND p.day_cap_kind = 'limited'
                    AND p.day_cap_micro_usd > 0",
            )
            .bind(p)
            .bind(today.date())
            .fetch_optional(&mut *conn)
            .await
            .map_err(|e| WalletError::Ledger(fault_of(e, Table::Payer)))?;
            tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t0));
            Ok(row.map(|(gen,)| format!("{}|{}", today.date(), gen)))
        }
        .instrument(span)
        .await
    }

    /// Advances the budget period for `p`'s current day under the payer_day row lock.
    /// `expected_period` is the token from a prior `daily_budget_period` call; the update is
    /// refused if it no longer matches (CAS guard against races).
    pub async fn reset_daily_budget(
        &self,
        p: Payer,
        expected_period: &str,
    ) -> Result<BudgetReset, WalletError> {
        let span = tracing::info_span!(Span::ResetDailyBudget.name(), exec_ms = tracing::field::Empty);
        async {
            let t0 = self.core.clock.now();
            let mut conn = self.core.acquire().await?;
            let now = self.core.clock.now();
            let (outcome, o_period, o_cap): (ResetOutcome, Option<String>, i64) = sqlx::query_as(
                "SELECT o_outcome, o_period, o_cap FROM budget.reset_budget_period($1, $2, $3)",
            )
            .bind(p)
            .bind(expected_period)
            .bind(now)
            .fetch_one(&mut *conn)
            .await
            .map_err(|e| WalletError::Ledger(fault_of(e, Table::PayerDay)))?;
            tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t0));
            match outcome {
                ResetOutcome::Reset => {
                    let period = o_period.ok_or(WalletError::Ledger(corrupt(Table::PayerDay)))?;
                    // Reset preserves the room occupied by outstanding purchases.
                    let remaining = Usd::from_col(o_cap)
                        .ok_or(WalletError::Ledger(corrupt(Table::PayerDay)))?;
                    Ok(BudgetReset::Reset { period, remaining })
                }
                ResetOutcome::PeriodChanged => Ok(BudgetReset::PeriodChanged),
                ResetOutcome::NoLimit => Ok(BudgetReset::Unavailable),
            }
        }
        .instrument(span)
        .await
    }
}

/// A page row as an `Activity`, with the number it was drawn under. A row that does not say what its kind promises is the ledger
/// lying, never a gap to fill.
fn activity_of(row: &PgRow) -> Result<(i64, Activity), ReadError> {
    let g = read_fault(Table::Line);
    let bad = || ReadError::Ledger(corrupt(Table::Line));
    let seq: i64 = row.try_get("seq").map_err(&g)?;
    let at: DateTime<Utc> = row.try_get("at").map_err(&g)?;
    let kind: String = row.try_get("kind").map_err(&g)?;
    let usd = |n: i64| Usd::from_col(n).ok_or_else(bad);
    match EntryKind::from_col(&kind).ok_or_else(bad)? {
        EntryKind::TopUp => {
            let amount: i64 = row.try_get("amount").map_err(&g)?;
            let top_up_kind: String = row.try_get("top_up_kind").map_err(&g)?;
            let reference: String = row.try_get("reference").map_err(&g)?;
            Ok((
                seq,
                Activity::TopUp {
                    at,
                    amount: usd(amount)?,
                    kind: TopUpKind::from_col(&top_up_kind).ok_or_else(bad)?,
                    reference: Reference::new(&reference).map_err(|_cause| bad())?,
                },
            ))
        }
        EntryKind::TransferOut => transfer_of(row, seq, at, TransferDirection::Out),
        EntryKind::TransferIn => transfer_of(row, seq, at, TransferDirection::In),
        EntryKind::Line => {
            let line_id: LineId = row.try_get("line").map_err(&g)?;
            let unit_id: UnitId = row.try_get("unit_id").map_err(&g)?;
            let state = line_state_of(row)?;
            Ok((
                seq,
                Activity::Line {
                    at,
                    line_id,
                    unit_id,
                    state,
                },
            ))
        }
    }
}

/// A transfer row of the page: `other_payer` and `other_noun_id` are the wallet at the far end of the receipt and the noun it was made from, whichever way the credit went.
fn transfer_of(row: &PgRow, seq: i64, at: DateTime<Utc>, direction: TransferDirection) -> Result<(i64, Activity), ReadError> {
    let g = read_fault(Table::CreditTransfer);
    let amount: i64 = row.try_get("amount").map_err(&g)?;
    let other: Payer = row.try_get("other_payer").map_err(&g)?;
    // NOT NULL on the receipt, so a NULL here is the ledger lying and fails the read.
    let other_noun_id: Uuid = row.try_get("other_noun_id").map_err(&g)?;
    let amount = Usd::from_col(amount).ok_or_else(|| ReadError::Ledger(corrupt(Table::CreditTransfer)))?;
    Ok((seq, Activity::Transfer { at, direction, other, other_noun_id, amount }))
}

/// A line row as a `LineState`: the one decoder of a line's columns (`state`, `line_amount`, `ended_at`, `billed`, `absorbed`,
/// `allowance_id`), shared by the activity page and `lines`. A row whose state and its end disagree is the ledger lying, never a gap to fill.
fn line_state_of(row: &PgRow) -> Result<LineState, ReadError> {
    let g = read_fault(Table::Line);
    let bad = || ReadError::Ledger(corrupt(Table::Line));
    let usd = |n: i64| Usd::from_col(n).ok_or_else(bad);
    let state: String = row.try_get("state").map_err(&g)?;
    let amount: i64 = row.try_get("line_amount").map_err(&g)?;
    let ended_at: Option<DateTime<Utc>> = row.try_get("ended_at").map_err(&g)?;
    match (LineCol::from_col(&state).ok_or_else(bad)?, ended_at) {
        (LineCol::SetAside, None) => Ok(LineState::SetAside { amount: usd(amount)? }),
        (LineCol::Released, Some(at)) => Ok(LineState::Released {
            at,
            amount: usd(amount)?,
        }),
        (LineCol::Billed, Some(at)) => {
            let billed: Option<i64> = row.try_get("billed").map_err(&g)?;
            let absorbed: Option<i64> = row.try_get("absorbed").map_err(&g)?;
            let allowance_id: Option<AllowanceId> = row.try_get("allowance_id").map_err(&g)?;
            let (Some(billed), Some(absorbed), Some(allowance_id)) = (billed, absorbed, allowance_id) else {
                return Err(bad());
            };
            Ok(LineState::Billed {
                at,
                allowance_id,
                amount: usd(amount)?,
                billed: usd(billed)?,
                absorbed: usd(absorbed)?,
            })
        }
        _ => Err(bad()),
    }
}

#[async_trait]
impl Wallets for PgLedger {
    async fn open_wallet(&self, p: Payer) -> Result<Applied, WalletError> {
        let span = tracing::info_span!(
            Span::OpenWallet.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        self.open_wallet_in(p).instrument(span).await
    }

    async fn top_up(&self, p: Payer, top_up: TopUp, key: IdemKey) -> Result<ToppedUp, WalletError> {
        let span = tracing::info_span!(
            Span::TopUp.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        async {
            let t0 = self.core.clock.now();
            let mut conn = self.core.acquire().await?;
            tracing::Span::current().record("wait_pool_ms", since_ms(&self.core.clock, t0));
            let t1 = self.core.clock.now();
            let mut tx = conn.begin().await.map_err(wallet_fault)?;
            let (answer, _posted_at) = self.top_up_in(&mut tx, p, top_up, key).await?;
            tx.commit().await.map_err(wallet_fault)?;
            tracing::Span::current().record("exec_ms", since_ms(&self.core.clock, t1));
            Ok(answer)
        }
        .instrument(span)
        .await
    }

    async fn wallet(&self, p: Payer) -> Result<WalletNow, ReadError> {
        let span = tracing::info_span!(Span::Wallet.name(), exec_ms = tracing::field::Empty);
        self.wallet_in(p).instrument(span).await
    }

    async fn bill(&self, f: BillOptions<'_>) -> Result<Billing, WalletError> {
        let span = tracing::info_span!(
            Span::Bill.name(),
            wait_pool_ms = tracing::field::Empty,
            exec_ms = tracing::field::Empty
        );
        self.bill_in(f).instrument(span).await
    }

    async fn activity(&self, p: Payer, options: ActivityOptions) -> Result<ActivityPage, ReadError> {
        let span = tracing::info_span!(Span::Activity.name(), exec_ms = tracing::field::Empty);
        self.activity_in(p, options).instrument(span).await
    }

    async fn lines(&self, p: Payer, ids: &[LineId]) -> Result<Vec<(LineId, LineState)>, ReadError> {
        let span = tracing::info_span!(Span::Lines.name(), exec_ms = tracing::field::Empty);
        self.lines_in(p, ids).instrument(span).await
    }

    async fn daily_totals(
        &self,
        p: Payer,
        last_days: NonZeroU8,
    ) -> Result<Vec<DailyTotal>, ReadError> {
        let span = tracing::info_span!(Span::DailyTotals.name(), exec_ms = tracing::field::Empty);
        self.daily_totals_in(p, last_days).instrument(span).await
    }

    async fn audit_wallet(&self, p: Payer) -> Result<Vec<WalletDrift>, ReadError> {
        let span = tracing::info_span!(Span::AuditWallet.name(), exec_ms = tracing::field::Empty);
        self.audit_wallet_in(p).instrument(span).await
    }
}
