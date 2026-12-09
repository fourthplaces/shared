//! The wallet: what a payer paid in, minus what its work really cost it. Work sets its money aside once, as lines;
//! when its spending has really stopped it is billed what it cost, never more than its line; the rest of the line is let go.
//!
//! ```text
//! balance    = topped up + transferred in - billed - transferred out     signed: InCredit or Overdrawn
//! held       = the lines still set aside
//! money left = balance - held                      signed: Open (above zero) or Closed
//! ```
//!
//! Credit that moves between wallets is neither a top-up nor a bill: it has its own two counters, so the daily totals (top-ups and bills) mean what they always meant.
//!
//! Two things make the debt bounded for legacy capped lines: a set-aside needs money left above zero and sets the WHOLE of its lines
//! aside, and a bill never passes its line. Actual-cost lines (`Line::actual_cost`) may bill beyond their set-aside amount; the caller
//! authorises that explicitly and the wallet's balance reflects the full bill.

use std::num::{NonZeroU32, NonZeroU8};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use uuid::Uuid;

#[cfg(any(feature = "pg", feature = "fakes"))]
use crate::errors::{LedgerFault, Table};
use crate::errors::{ReadError, WalletError};
use crate::ids::{
    AllowanceId, AllowanceKey, BadValue, Cap, Day, IdemKey, LineId, Payer, Reference, UnitId,
};
use crate::reads::Applied;
use crate::usd::Usd;

/// Money set aside for one piece of work.
///
/// Two constructors, two billing behaviours:
/// - [`Line::of`] — legacy capped: `bill` charges `min(share, amount)`; any excess past the
///   set-aside is absorbed by the operator. `amount` is the ceiling.
/// - [`Line::actual_cost`] — the work's full true share is charged with zero absorbed; `amount`
///   is still set aside and held against the wallet balance, but the final bill may exceed it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Line {
    pub(crate) line_id: LineId,
    pub(crate) unit_id: UnitId,
    pub(crate) amount: Usd,
    pub(crate) actual_cost: bool,
}

impl Line {
    /// Legacy capped line. `bill` charges at most `amount`; overruns are absorbed by the operator.
    /// An amount of zero sets nothing aside and could never be billed, so it is refused here and not found out by a CHECK.
    pub fn of(line_id: LineId, unit_id: UnitId, amount: Usd) -> Result<Line, BadValue> {
        if amount == Usd::ZERO {
            return Err(BadValue::Zero);
        }
        Ok(Line { line_id, unit_id, amount, actual_cost: false })
    }

    /// Actual-cost line. `bill` charges the full true share with zero absorbed; the payer pays
    /// exactly what the work cost. Set-aside and held-counter logic are identical to a legacy line.
    /// An amount of zero sets nothing aside and could never be billed.
    pub fn actual_cost(line_id: LineId, unit_id: UnitId, amount: Usd) -> Result<Line, BadValue> {
        if amount == Usd::ZERO {
            return Err(BadValue::Zero);
        }
        Ok(Line { line_id, unit_id, amount, actual_cost: true })
    }
}

/// How strictly the wallet must be funded before a set-aside is accepted.
///
/// `OpenWallet` requires only that money left is above zero; a bill can exceed the wallet's spare (bounded by the line). Used for
/// fixed-price group and job lines where the debt bound is the design. `FullAmount` requires that the wallet holds at least the total
/// of all requested lines before writing anything; used for personal, caller-priced purchases.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalletCoverage {
    /// Money left only has to be above zero. The wallet may end up owing up to the line's amount.
    OpenWallet,
    /// The wallet must hold at least the total of the lines requested; a wallet that is open but short refuses too.
    FullAmount,
}

/// What a set-aside answers. Only `Now` wrote anything; the other two are answers, not faults.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetAside {
    /// Every line is set aside, in the caller's transaction: they land or fail with the work they are for.
    Now,
    /// Money left was not above zero; nothing was written. The same read the dashboard shows.
    OutOfMoney(WalletNow),
    /// The payer has no wallet (one nobody declared has none either).
    NoWallet,
}

/// Top-ups minus bills. Signed, and `Usd` cannot hold a debt, hence two arms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Balance {
    InCredit(Usd),
    Overdrawn(Usd),
}

/// Money left, not balance: its own type, so a balance is never read as a promise to start work.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WalletState {
    /// Money left is above zero: new work may set money aside, up to `spare` before the next set-aside would be refused.
    Open { spare: Usd },
    /// Money left is zero or below: start nothing new; what was set aside finishes. `short` is how far below one is.
    Closed { short: Usd },
    /// This workspace uses its configured daily cap rather than its prepaid balance for admission.
    /// Set permanently after any successful `reset_daily_budget` call.
    DailyBudget,
}

/// One read of a wallet. `Closed` is a statement about promises and not about spending: lines set aside count against money left, so a
/// wallet with money in it can read `Closed` while work is in flight. `held` is why, and is shown beside the word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WalletNow {
    pub balance: Balance,
    pub held: Usd,
    pub state: WalletState,
}

impl WalletNow {
    /// Whether the wallet holds nothing: no money in it, none owed and nothing set aside. Only then is it settled with no residue.
    pub fn holds_nothing(&self) -> bool {
        matches!(self.balance, Balance::InCredit(left) if left.micro_usd() == 0) && self.held.micro_usd() == 0
    }
}

/// The five stored counters of a wallet, as one value so no caller can swap two figures of the same type. Every balance Budget reads, in
/// either ledger, is made from this.
#[cfg(any(feature = "pg", feature = "fakes"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct WalletCounters {
    pub(crate) topped_up: i128,
    pub(crate) transferred_in: i128,
    pub(crate) billed: i128,
    pub(crate) transferred_out: i128,
    pub(crate) held: i128,
}

#[cfg(any(feature = "pg", feature = "fakes"))]
impl WalletCounters {
    /// Money in minus money out, signed: the balance before it is stated as a `Usd`.
    pub(crate) fn balance(&self) -> i128 {
        self.topped_up + self.transferred_in - self.billed - self.transferred_out
    }
}

#[cfg(any(feature = "pg", feature = "fakes"))]
impl WalletNow {
    /// The one place the counters become a balance and a state, for both ledgers. A figure `Usd` cannot say is a total the read
    /// cannot give, never a clamped one.
    pub(crate) fn of(c: WalletCounters) -> Result<WalletNow, LedgerFault> {
        let out_of_range = LedgerFault::OutOfRange {
            table: Table::Wallet.name(),
        };
        let usd = |n: i128| match i64::try_from(n) {
            Ok(v) => Usd::from_col(v).ok_or(out_of_range.clone()),
            Err(_cause) => Err(out_of_range.clone()),
        };
        let balance = c.balance();
        let left = balance - c.held;
        Ok(WalletNow {
            balance: if balance >= 0 {
                Balance::InCredit(usd(balance)?)
            } else {
                Balance::Overdrawn(usd(-balance)?)
            },
            held: usd(c.held)?,
            state: if left > 0 {
                WalletState::Open { spare: usd(left)? }
            } else {
                WalletState::Closed { short: usd(-left)? }
            },
        })
    }
}

code_enum! {
    /// Why money came in: a customer paid; the operator gave it (the opening credit); the operator fixed a wrong bill. An audit can tell a
    /// payment from an apology.
    #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
    pub enum TopUpKind {
        Payment => "payment",
        Credit => "credit",
        Correction => "correction",
    }
}

/// Money into a wallet. `amount` is only ever added, so it is a `Cap` (above zero).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TopUp {
    pub amount: Cap,
    pub kind: TopUpKind,
    pub reference: Reference,
}

/// Whether a top-up changed anything: the same answer as a grant's, plus the refusal of a key reused for something else.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ToppedUp {
    Now,
    /// The ledger already held exactly this top-up under this key.
    Already,
    /// The key was used for another amount, kind or reference: nothing was credited, because crediting nothing in silence would lose
    /// the money an operator thinks they paid in.
    KeyConflict { recorded: TopUp, asked: TopUp },
}

/// The end of a piece of work: bill its parts, let the rest go.
#[derive(Debug, Clone, Copy)]
pub struct BillOptions<'a> {
    /// The allowance whose spending the bill is taken from.
    pub allowance: AllowanceKey,
    /// What the caller split: the allowance's floor (stated plus unclaimed) at the instant it read it. A compare-and-set token, so a split
    /// of a stale figure is refused (`FloorMoved`); budget derives nothing from it.
    pub floor: Usd,
    /// Each line to bill and its share of what was spent. The bill is the share, never more than the line; the excess is `absorbed`.
    pub parts: &'a [(LineId, Usd)],
    /// Lines to let go unbilled.
    pub release: &'a [LineId],
    /// The caller's word that no work key of the allowance can still be spending (it read its own database clock). Budget compares no time.
    pub keys_dead: bool,
}

/// What one bill billed, in total over its parts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Bill {
    pub billed: Usd,
    /// What the parts cost beyond their lines: absorbed by the operator, written down and never dropped.
    pub absorbed: Usd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Billing {
    Now(Bill),
    /// Every line it names already ended: it ran before, and nothing moved.
    Already,
    /// A work key of the allowance may still be spending: nothing was written; ask again later.
    NotYet,
    /// The allowance's floor is not the one the split was made from: nothing was written; read it again and split again.
    FloorMoved,
}

/// Where an activity page stops. Opaque and only `activity` hands one out: inside it is the number of the last row shown. A host that carries it on a wire of its own writes it with `to_text` and reads
/// it back with `from_text`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ActivityCursor(pub(crate) i64);

impl ActivityCursor {
    /// The cursor as text a host can carry: the number of the last row shown, printed.
    pub fn to_text(self) -> String {
        self.0.to_string()
    }

    /// The cursor `to_text` wrote, or `None` for any other text. Read strictly, because the cursor is handed back and a spelling this crate never wrote (`+5`, `05`, `0`) is not guessed at: the wallet numbers its rows from 1.
    pub fn from_text(text: &str) -> Option<ActivityCursor> {
        let Ok(number) = text.parse::<i64>() else {
            return None;
        };
        (number >= 1 && number.to_string() == text).then_some(ActivityCursor(number))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ActivityOptions {
    pub limit: NonZeroU32,
    pub after: Option<ActivityCursor>,
}

/// A page, newest first. `next` is `None` exactly on the last page.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ActivityPage {
    pub items: Vec<Activity>,
    pub next: Option<ActivityCursor>,
}

/// One row of the activity: money in, one line, or credit moved to or from another wallet. Ids, money, times and states only: budget never learns what a line was for.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Activity {
    TopUp {
        at: DateTime<Utc>,
        amount: Usd,
        kind: TopUpKind,
        reference: Reference,
    },
    /// `at` is when the line was set aside.
    Line {
        at: DateTime<Utc>,
        line_id: LineId,
        unit_id: UnitId,
        state: LineState,
    },
    /// Credit that moved between this wallet and `other`. The same receipt is one `Out` row in the wallet it left and one `In` row in the
    /// wallet it reached.
    Transfer {
        at: DateTime<Utc>,
        direction: TransferDirection,
        other: Payer,
        /// The id of the noun `other` was made from (`Payer::of`), kept on the receipt because that hash cannot be undone.
        other_noun_id: Uuid,
        amount: Usd,
    },
}

/// Which way a transfer went, as the wallet reading it sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TransferDirection {
    /// Credit came into this wallet from `other`.
    In,
    /// Credit left this wallet for `other`.
    Out,
}

/// What `PgLedger::transfer_credit_in` answers. Only `Moved` wrote anything; a refusal wrote nothing and leaves the caller's transaction as it was.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum CreditTransfer {
    Moved(TransferReceipt),
    Refused(TransferRefusal),
}

/// The one receipt of a transfer, as written. Both seqs are the numbers the two wallets drew for it, so each shows in that wallet's `activity`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TransferReceipt {
    pub from: Payer,
    pub from_seq: u64,
    pub to: Payer,
    pub to_seq: u64,
    pub amount: Usd,
    pub at: DateTime<Utc>,
}

/// Why a transfer wrote nothing. Each is an answer about the wallets, not a fault of the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum TransferRefusal {
    /// The source and the destination are one payer: credit cannot move to itself.
    SamePayer,
    /// This payer has no wallet. The caller opens the destination's (`ensure_wallet_in`) before it transfers.
    NoWallet(Payer),
    /// The source does not hold exactly the expected balance with nothing set aside: it holds `now`. More, less, a debt and a line set
    /// aside are all this one answer, because the expected amount is the whole of what the caller decided to move.
    SourceChanged(WalletNow),
    /// The destination's balance with the credit added is more than Budget can state; the destination now reads `now`.
    DestinationTooLarge(WalletNow),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum LineState {
    SetAside {
        amount: Usd,
    },
    Billed {
        at: DateTime<Utc>,
        /// Equal to the allowance stored on every vendor call of the work: join it to see them.
        allowance_id: AllowanceId,
        amount: Usd,
        billed: Usd,
        absorbed: Usd,
    },
    Released {
        at: DateTime<Utc>,
        amount: Usd,
    },
}

/// One UTC day: what came in, what was billed, and what the operator absorbed past the lines. A bill lands on the day its bill ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DailyTotal {
    pub day: Day,
    pub topped_up: Usd,
    pub billed: Usd,
    pub absorbed: Usd,
}

#[cfg(feature = "contract-suite")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum WalletCounter {
    ToppedUp,
    #[cfg(feature = "pg")]
    TransferredIn,
    Billed,
    #[cfg(feature = "pg")]
    TransferredOut,
    Held,
}

/// One stored counter that disagrees with its recomputation from rows. All five are above zero by CHECK, so `Usd` holds them.
#[cfg(feature = "contract-suite")]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct WalletDrift {
    pub(crate) counter: WalletCounter,
    pub(crate) stored: Usd,
    pub(crate) recomputed: Usd,
}

/// The result of a `reset_daily_budget` call.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum BudgetReset {
    /// The generation was advanced; `period` is the new opaque token; `remaining` is headroom in
    /// the new period (`Remaining::Over` when carried outstanding purchases exceed the daily cap).
    Reset { period: String, remaining: crate::reads::Remaining },
    /// The token did not match current state; the caller should re-read and retry.
    PeriodChanged,
    /// The payer has no positive finite daily cap; reset is not applicable.
    Unavailable,
}

/// The wallet's verbs, on both ledgers. `set_aside_in` is the one that is not here: it shares the caller's transaction, so it exists on
/// `PgLedger` only. Reads take no lock and each is one statement's snapshot, so no two of them promise to agree while a bill lands.
#[async_trait]
pub trait Wallets: Send + Sync {
    /// Idempotent. A payer nobody declared is `UnknownPayer`.
    async fn open_wallet(&self, p: Payer) -> Result<Applied, WalletError>;
    /// Credits once under `key`. Debt is paid first with no extra rule, because the balance is top-ups plus credit transferred in, minus bills and credit transferred out.
    async fn top_up(&self, p: Payer, top_up: TopUp, key: IdemKey) -> Result<ToppedUp, WalletError>;
    async fn wallet(&self, p: Payer) -> Result<WalletNow, ReadError>;
    /// Bills the parts and lets the release go, once, in one transaction, after the allowance's spending has stopped.
    async fn bill(&self, f: BillOptions<'_>) -> Result<Billing, WalletError>;
    /// A page of every top-up, every line and every transfer, newest first, in the order the wallet numbered them.
    async fn activity(&self, p: Payer, options: ActivityOptions) -> Result<ActivityPage, ReadError>;
    /// The state of the named lines of one payer, in the order asked; an id named twice answers twice. A line that does not exist, or
    /// belongs to another payer, has no entry: a caller never learns another payer's lines. Free: no lock, one statement's snapshot, as
    /// `activity` is. The ids are not capped: the one caller names a handful, and a cap would need an arm on `ReadError` for a case
    /// nobody can reach.
    async fn lines(&self, p: Payer, ids: &[LineId]) -> Result<Vec<(LineId, LineState)>, ReadError>;
    /// Exactly `last_days` rows, today first; a day with nothing in it is zeros. Only bills count: work still running is held and in no day.
    async fn daily_totals(&self, p: Payer, last_days: NonZeroU8)
        -> Result<Vec<DailyTotal>, ReadError>;
}

/// Internal projection-counter verifier used by the crate's own contract suite.
#[cfg(feature = "contract-suite")]
#[async_trait]
pub(crate) trait AuditWallet: Send + Sync {
    async fn audit_wallet(&self, p: Payer) -> Result<Vec<WalletDrift>, ReadError>;
}
