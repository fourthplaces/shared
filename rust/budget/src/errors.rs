//! The refusals and faults. No `Other(String)`, no error decided by message text, no sqlx type in
//! any public error.

use thiserror::Error;
use uuid::Uuid;

use crate::ids::{
    AllowanceKey, AnyPayer, Cap, Day, DayCap, IdemKey, LineId, Payer, ReservationId, SealReason, WorkKey,
};
use crate::usd::{HoldError, Usd};

/// The ledger could not answer, in five variants, one per thing a CALLER DOES about it. Which
/// SQLSTATE, which table, which lock is DATA beside the variant, never another variant: the world
/// of Postgres failures is open-ended and a caller never switched on any of its members.
/// Classified from typed errors and SQLSTATE only, inside `pg`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum LedgerFault {
    /// Could not answer now: pool timeout, lost connection, server shutdown. Stop spending and end
    /// the unit; `pay_once` retries later under the SAME key. Never read as "$0 spent".
    #[error("ledger unavailable")]
    Unavailable,
    /// Contention: a lock or statement timeout, a serialization failure. Retry later; the ledger
    /// never retries it inside a call, except the outbox, which re-submits every settle.
    #[error("ledger busy ({sqlstate:?})")]
    Busy { sqlstate: Sqlstate },
    /// The role cannot write: stop and page an operator.
    #[error("role not permitted to write")]
    NotPermitted,
    /// An amount the ledger holds does not fit where it was asked for: a counter or total above
    /// `i64::MAX` micro-dollars read as a `Usd`, or SQLSTATE 22003 (a counter past its column) during
    /// a write. The counters are exact, so the money is recorded; it is the READ that cannot say it.
    /// `table` is the schema table's name. Never a clamped or wrapped figure, never retried.
    #[error("amount out of range in {table}")]
    OutOfRange { table: &'static str },
    /// A bug or an outside writer: a deadlock, a violated constraint, an unreadable row, anything
    /// the ledger did not classify. Stop, log, never read past it. `table` names what was being
    /// read or written when it is known.
    #[error("ledger bug ({sqlstate:?}, table {table:?})")]
    Bug {
        sqlstate: Sqlstate,
        table: Option<&'static str>,
    },
}

impl LedgerFault {
    /// A bug or an outside writer: stop, log, never read past it.
    pub fn is_bug(&self) -> bool {
        matches!(
            self,
            LedgerFault::Bug { .. } | LedgerFault::OutOfRange { .. }
        )
    }
}

/// A row that will not decode into what the schema promises: the ledger lying, not the caller.
#[cfg(any(feature = "pg", feature = "fakes"))]
pub(crate) fn corrupt(table: Table) -> LedgerFault {
    LedgerFault::Bug {
        sqlstate: Sqlstate::NotReported,
        table: Some(table.name()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sqlstate {
    Code([u8; 5]),
    /// A non-database error.
    NotReported,
}

/// The schema's tables, for the engine's own bookkeeping. Public API says a table by its name
/// (`Table::name`): a new table is a new row of data, not a new public variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[cfg_attr(
    not(any(feature = "pg", feature = "fakes")),
    allow(dead_code, reason = "the organ build has no engine to name the other tables")
)]
pub(crate) enum Table {
    Payer,
    PayerDay,
    Allowance,
    Grant,
    Meter,
    Reservation,
    DayRefusal,
    Wallet,
    TopUp,
    Line,
    /// Only the Postgres half writes transfers; the fake ledger has none.
    #[cfg(feature = "pg")]
    CreditTransfer,
    /// The schema as a whole: what a migration writes, which is no one table. Only the Postgres migration names it, so a build without `pg`
    /// does not have it (the workspace lints make a variant nothing builds an error).
    #[cfg(feature = "pg")]
    Schema,
}

impl Table {
    pub(crate) fn name(self) -> &'static str {
        match self {
            Table::Payer => "payer",
            Table::PayerDay => "payer_day",
            Table::Allowance => "allowance",
            Table::Grant => "grant",
            Table::Meter => "meter",
            Table::Reservation => "reservation",
            Table::DayRefusal => "day_refusal",
            Table::Wallet => "wallet",
            Table::TopUp => "top_up",
            Table::Line => "line",
            #[cfg(feature = "pg")]
            Table::CreditTransfer => "credit_transfer",
            #[cfg(feature = "pg")]
            Table::Schema => "schema",
        }
    }
}

/// First full of: Overrun, Meter, Allowance, PayerDay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Limit {
    PayerDay,
    Allowance,
    Meter,
    Overrun,
}

impl Limit {
    /// A stable name for a wire value or a column.
    pub fn name(self) -> &'static str {
        match self {
            Limit::PayerDay => "payer_day",
            Limit::Allowance => "allowance",
            Limit::Meter => "meter",
            Limit::Overrun => "overrun",
        }
    }
}

code_set!(Limit, name, [PayerDay, Allowance, Meter, Overrun]);

/// One shape for all four limits. `counted = settled + unconfirmed`; `settled` includes unclaimed,
/// free (0) and overrun excess; `asked` is the whole hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
#[error("out of money: {} (cap {cap}, settled {settled}, unconfirmed {unconfirmed}, asked {asked})", limit.name())]
pub struct Exhausted {
    /// The UTC day evaluated by admission, captured before the database call.
    pub day: Day,
    pub limit: Limit,
    pub cap: Usd,
    pub settled: Usd,
    pub unconfirmed: Usd,
    pub asked: Usd,
}

impl Exhausted {
    /// The end of the admission day. For a payer-day refusal, new room becomes available then.
    /// A hold larger than the entire cap still cannot fit after this instant.
    pub fn resets_at(self) -> chrono::DateTime<chrono::Utc> {
        self.day.date().and_time(chrono::NaiveTime::MIN).and_utc() + chrono::Duration::days(1)
    }

    /// Returns the stricter exhaustion when merging concurrent calls (earlier wins ties).
    /// Matches admission order (`Overrun > Meter > Allowance > PayerDay`), so waiting for UTC
    /// midnight never masks an exhausted allowance, meter, or overrun cap.
    #[must_use]
    pub fn more_severe(self, other: Exhausted) -> Exhausted {
        if self.severity() >= other.severity() {
            self
        } else {
            other
        }
    }

    /// Folds `incoming` into `slot`, keeping the stricter exhaustion (earlier wins ties).
    pub fn merge_into(slot: &mut Option<Exhausted>, incoming: Exhausted) {
        *slot = Some(match slot.take() {
            Some(prev) => prev.more_severe(incoming),
            None => incoming,
        });
    }

    fn severity(self) -> u8 {
        match self.limit {
            Limit::Overrun => 3,
            Limit::Meter => 2,
            Limit::Allowance => 1,
            Limit::PayerDay => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
pub enum Misuse {
    #[error("unknown payer {payer}")]
    UnknownPayer { payer: Uuid },
    #[error("key {key} names a recorded replay, not a call")]
    KeyIsReplay { key: Uuid },
    #[error("key {key} belongs to another payer or allowance")]
    KeyOwnedElsewhere { key: Uuid },
    #[error("bad hold: {0}")]
    BadHold(HoldError),
}

/// This call gave no answer: end this unit of work. Every variant except `TaskLost` stopped before
/// dispatch, so `call` was never invoked. With `TaskLost`, `call` may have run.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum Stopped {
    /// The cap this call goes through (or one above it) ended: its closure returned, or the
    /// app's sweep sealed it. Never money.
    #[error("sealed ({reason:?})")]
    Sealed { reason: SealReason },
    #[error("cancelled before dispatch")]
    Cancelled,
    /// The ledger faulted before this call's hold was admitted, so `call` was never invoked. `id` is
    /// the reservation ID (`pay`: the one it minted; `pay_once`: the caller's key), not a receipt.
    /// A reserve whose reply was lost may have committed, so a row may exist under `id` and may
    /// need a void. For `pay_once`, retry later under the same key.
    #[error("ledger down on reservation {id}: {fault}")]
    LedgerDown { fault: LedgerFault, id: Uuid },
    /// The task carrying this call ended without answering: aborted (runtime shutdown) or dead.
    /// Nothing is known about the call or the ledger from here: `call` may have run and money may
    /// have moved. `id` is the reservation ID, as in `LedgerDown`, not a receipt. Any row under it
    /// is closed by the task's guard through the outbox, or by the app's sweep, never by this
    /// caller. For `pay_once`, read the key before sending again.
    #[error("the task carrying reservation {id} was lost")]
    TaskLost { id: Uuid },
    #[error("misuse: {0}")]
    Misuse(Misuse),
    /// This worker may not buy for this work. No row was written, so nothing went out and no money moved.
    #[error(transparent)]
    Authority(AuthorityFailed),
}

/// Why a worker may not act for named work. Never about money.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum AuthorityFailed {
    /// Another worker owns the work now, or nobody does.
    #[error("this worker no longer owns the work")]
    Lost,
    /// Ownership could not be read, so it was not assumed. `reason` is the check's own words, kept for a person.
    #[error("whether this worker owns the work could not be checked: {reason}")]
    CheckFailed { reason: String },
}

impl Stopped {
    /// True: `Misuse`; `LedgerDown` whose fault is a bug. A seal, a cancel and a lost task are never
    /// a bug the CALLER can act on.
    pub fn is_bug(&self) -> bool {
        match self {
            Stopped::Misuse(_) => true,
            Stopped::LedgerDown { fault, .. } => fault.is_bug(),
            Stopped::Sealed { .. }
            | Stopped::Cancelled
            | Stopped::TaskLost { .. }
            | Stopped::Authority(_) => false,
        }
    }

    /// Returns the higher-severity stop when merging concurrent calls (earlier wins ties).
    ///
    /// Order derived from `budget`'s contract:
    /// 1. `TaskLost`               — call may have dispatched and moved money (carries reservation `id`)
    /// 2. `LedgerDown`             — reserve may have committed (carries reservation `id`)
    /// 3. `Misuse`                 — permanent caller bug
    /// 4. `Authority(Lost)`        — permanent worker fence loss
    /// 5. `Authority(CheckFailed)` — transient authority check failure
    /// 6. `Sealed`                 — scope closed
    /// 7. `Cancelled`              — cancelled before dispatch
    #[must_use]
    pub fn more_severe(self, other: Stopped) -> Stopped {
        if self.severity() >= other.severity() {
            self
        } else {
            other
        }
    }

    /// Folds `incoming` into `slot`, keeping the higher-severity stop (earlier wins ties).
    pub fn merge_into(slot: &mut Option<Stopped>, incoming: Stopped) {
        *slot = Some(match slot.take() {
            Some(prev) => prev.more_severe(incoming),
            None => incoming,
        });
    }

    /// Returns the highest-severity stop in `stops` (earlier wins ties), or `None` if empty.
    pub fn most_severe(stops: impl IntoIterator<Item = Stopped>) -> Option<Stopped> {
        stops.into_iter().reduce(Stopped::more_severe)
    }

    fn severity(&self) -> u8 {
        match self {
            Stopped::TaskLost { .. } => 6,
            Stopped::LedgerDown { .. } => 5,
            Stopped::Misuse(_) => 4,
            Stopped::Authority(AuthorityFailed::Lost) => 3,
            Stopped::Authority(AuthorityFailed::CheckFailed { .. }) => 2,
            Stopped::Sealed { .. } => 1,
            Stopped::Cancelled => 0,
        }
    }
}

/// One budget-level halt merged across concurrent calls: `Stopped` always outranks `OutOfMoney`,
/// and stricter `Stopped` / `Exhausted` variants always win regardless of task completion order.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[must_use]
pub enum Halt {
    Stopped(Stopped),
    OutOfMoney(Exhausted),
}

impl Halt {
    pub fn more_severe(self, other: Halt) -> Halt {
        match (self, other) {
            (Halt::Stopped(a), Halt::Stopped(b)) => Halt::Stopped(a.more_severe(b)),
            (Halt::Stopped(a), Halt::OutOfMoney(_)) => Halt::Stopped(a),
            (Halt::OutOfMoney(_), Halt::Stopped(b)) => Halt::Stopped(b),
            (Halt::OutOfMoney(a), Halt::OutOfMoney(b)) => Halt::OutOfMoney(a.more_severe(b)),
        }
    }

    pub fn merge_into(slot: &mut Option<Halt>, incoming: Halt) {
        *slot = Some(match slot.take() {
            Some(prev) => prev.more_severe(incoming),
            None => incoming,
        });
    }

    pub fn most_severe(halts: impl IntoIterator<Item = Halt>) -> Option<Halt> {
        halts.into_iter().reduce(Halt::more_severe)
    }
}

/// Deliberately NOT `std::error::Error`: a hurried `?` into `anyhow` would turn "money ran out"
/// into "failed". The three-arm `match` is the only way through.
#[derive(Debug)]
pub enum PayError<E> {
    /// The money is out: FINISH with this value as your typed reason; never a failure.
    OutOfMoney(Exhausted),
    /// End this unit of work. `call` was never invoked, except with `TaskLost`, where it may have
    /// run.
    Stopped(Stopped),
    /// The call ran and failed; its cost is settled from `E::cost()`.
    Call {
        error: E,
        paid_ref: crate::ids::PaidRef,
    },
}

impl<E> PayError<E> {
    /// `Some` only for `Call`.
    pub fn paid_ref(&self) -> Option<crate::ids::PaidRef> {
        match self {
            PayError::Call { paid_ref, .. } => Some(*paid_ref),
            _ => None,
        }
    }
}

/// What `Spend::with_room` says when it did not start the job: `f` was dropped uncalled and no hold was made. One arm per thing a
/// caller does about it. Deliberately NOT `std::error::Error`, like `PayError`: a hurried `?` into `anyhow` would turn "no money" into
/// "failed", and a refused start is an honest answer to hand back, not a fault.
#[derive(Debug)]
pub enum StartFailed {
    /// The limit a plain `pay` of this hold would have named.
    OutOfMoney(Exhausted),
    /// The cap this Spend goes through ended: never money.
    Sealed { reason: SealReason },
    /// The ledger was asked about a payer nobody declared: a bug in the caller, which is not a ledger fault.
    Misuse(Misuse),
    /// The ledger could not say, or could not save the refusal it gave. Never read as "there is room" or as a daily pause.
    Ledger(LedgerFault),
}

impl<E> From<HoldError> for PayError<E> {
    fn from(e: HoldError) -> Self {
        PayError::Stopped(Stopped::Misuse(Misuse::BadHold(e)))
    }
}

/// A payer declared again with another day cap: the first cap stands, nothing was written. One
/// type because two doors declare payers and a conflict is the same fact at both: `Setup.payers` at
/// `PgLedger::open` (the only door for an ambient payer) and `Admin::create_payer`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Error)]
#[error("payer declared with another day cap: existing {existing:?}, asked {asked:?}")]
pub struct CapConflict {
    pub payer: AnyPayer,
    pub existing: DayCap,
    pub asked: DayCap,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum SetupError {
    #[error("unknown payer")]
    UnknownPayer(AnyPayer),
    #[error("allowance not open")]
    AllowanceNotOpen(AllowanceKey),
    #[error(transparent)]
    CapConflict(#[from] CapConflict),
    #[error("grant key reused with another amount")]
    KeyConflict {
        allowance: AllowanceKey,
        key: IdemKey,
        granted: Cap,
        asked: Cap,
    },
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
}

/// `seal_swept` of a nested or unknown cap.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum LifecycleError {
    #[error("cap not open")]
    CapNotOpen(WorkKey),
    /// Named work ends by its own `close`, under current authority. A sweep may not end it, and its holds stay
    /// visible to `stale_open_meters` and closable by `close_abandoned`.
    #[error("named work is closed by its own worker, never swept")]
    NamedWork(WorkKey),
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum ReadError {
    #[error("unknown payer")]
    UnknownPayer(AnyPayer),
    #[error("allowance not open")]
    AllowanceNotOpen(AllowanceKey),
    #[error("cap not open")]
    CapNotOpen(WorkKey),
    #[error("cursor belongs to another query")]
    CursorMismatch,
    /// The payer is declared and has no wallet: `open_wallet` was never called for it. Never an empty wallet or an empty page, which
    /// would read as "nothing happened yet".
    #[error("the payer has no wallet")]
    NoWallet(Payer),
    /// Budget's schema or tables are not present in this database (for example, a partial or
    /// unmigrated database opened read-only).
    #[error("budget schema or tables are not present in this database")]
    SchemaMissing,
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
}

/// A wallet verb that writes (`open_wallet`, `top_up`, `bill`, `set_aside_in`) did not land: nothing was written. One arm per thing the
/// caller does about it. A set-aside that finds no money or no wallet is an answer (`SetAside`), not an error here.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum WalletError {
    /// `open_wallet` of a payer nobody declared.
    #[error("unknown payer")]
    UnknownPayer(Payer),
    /// `top_up` of a payer with no wallet; a payer nobody declared has none either.
    #[error("the payer has no wallet")]
    NoWallet(Payer),
    /// `bill` named a line no set-aside ever made: a bug in the caller, which a bill must not skip, because skipping it would
    /// bill the rest and mark the work done with money still unaccounted for.
    #[error("no such line")]
    UnknownLine(LineId),
    /// The line is missing, belongs to another payer, is fixed-price, or has already ended: this
    /// payer has no open actual-cost line with that ID.
    #[error("the payer has no open actual-cost line with that ID")]
    NoOpenActualCostLine(LineId),
    /// `bill` named one line twice, or as a part and as a release: the bill it describes cannot be written once.
    #[error("a line is named twice")]
    LineNamedTwice(LineId),
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
}

/// `record_replay` refused. Each cause is its own arm and states only what the ledger holds: a real
/// call has no "recorded amount" to report, and an owner mismatch is not an amount mismatch.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum ReplayError {
    #[error("unknown cap")]
    UnknownCap(WorkKey),
    #[error("unknown payer")]
    UnknownPayer(AnyPayer),
    /// The id is a real call's reservation: a replay never overwrites money that moved.
    #[error("reservation {reservation:?} is a real call, not a replay")]
    IsRealCall { reservation: ReservationId },
    /// The id is a recorded replay of this owner's, recorded at another amount.
    #[error("reservation {reservation:?} is already recorded at {recorded}, not {attempted}")]
    OtherAmount {
        reservation: ReservationId,
        recorded: Usd,
        attempted: Usd,
    },
    /// The id belongs to another payer or allowance (Rule I: identity before anything else).
    #[error("reservation {reservation:?} belongs to another payer or allowance")]
    OtherOwner { reservation: ReservationId },
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
}

/// `PgLedger::open`: the policy checks (no I/O) first, then the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum OpenError {
    #[error("settle_concurrency {settle} must be below the pool's max_connections {pool}")]
    SettleNotBelowPool { settle: u32, pool: u32 },
    #[error("retry_initial_ms {initial} is above retry_max_ms {max}")]
    RetryBackwards { initial: u32, max: u32 },
    #[error("the OS refused the outbox thread")]
    OutboxStart,
    /// The database holds budget's tables but not this build's latest: a step of `budget::pg::migrate` has not been applied to it. Opening
    /// anyway would fail at the first paid call, mid-run, with a missing function. Nothing was written.
    #[error("budget step {name} has not been applied to this database: migrate it before opening the ledger")]
    MigrationMissing { name: &'static str },
    #[error(transparent)]
    CapConflict(#[from] CapConflict),
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
}

/// `ledger.allowance(..)`: the opening of one unit of money.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum AllowanceError {
    /// Never created: no lazy creation, no default payer.
    #[error("unknown payer")]
    UnknownPayer(Payer),
    /// The allowance key already belongs to another payer.
    #[error("the allowance belongs to another payer")]
    OwnerMismatch { existing: Payer },
    /// Asked for another opening cap than the FIRST one: the first stands, nothing was written.
    #[error("the allowance was opened with {existing}, asked {asked}")]
    NumbersChanged { existing: Usd, asked: Usd },
    /// The key was opened as a hard cap; re-opening it as a soft allocation is not allowed (or vice
    /// versa). The first kind stands, nothing was written.
    #[error("the allowance was opened with a conflicting mode (existing is_soft={existing_soft})")]
    ModeConflict { existing_soft: bool },
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
}

/// `allowance.with_work(..)`: the opening of one attempt. `f` is not run on any of these.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum CapError {
    /// The key is open: one live closure per key, and a crashed attempt's key stays open until
    /// the app's sweep seals it.
    #[error("the work key is already in use")]
    KeyInUse,
    /// The key already ended: a key is ONE attempt.
    #[error("the work key already ended ({reason:?})")]
    Sealed { reason: SealReason },
    /// Before `f` ran: nothing written.
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
}

/// `spend.with_cap(..)`: a nested cap. `f` is not run on any of these.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum NestError {
    /// This Spend is ambient: it has no cap to nest under.
    #[error("an ambient spend has no cap to nest under")]
    NotUnderCap,
    /// A sub-cap can never exceed its parent: never clamped.
    #[error("a sub-cap of {asked} exceeds its parent's {parent}")]
    ExceedsParent { parent: Usd, asked: Usd },
    #[error("nested caps go at most three levels deep")]
    TooDeep,
    #[error("the enclosing cap ended ({reason:?})")]
    Sealed { reason: SealReason },
    /// A Spend from named work could not open this cap, because its worker may not act for the work.
    #[error(transparent)]
    Authority(AuthorityFailed),
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
}

/// Named work could not be attached to, opened or closed. Every refusal here changed nothing. `Ledger` is the exception: it
/// is a store that did not give an answer, so what happened may not be known.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Error)]
pub enum WorkError {
    #[error(transparent)]
    Authority(AuthorityFailed),
    /// A new child under a closed scope. A closed scope stays closed.
    #[error("the enclosing scope ended ({reason:?})")]
    Sealed { reason: SealReason },
    /// This key belongs to a callback, whose own return ends it.
    #[error("this key belongs to a callback's work")]
    HeldByCallback,
    /// This root key belongs to another allowance.
    #[error("this work key belongs to another allowance")]
    OtherOwner,
    /// A child keeps the limit it was first opened with: `existing` stands.
    #[error("this scope was opened with {existing}, not {asked}")]
    NumbersChanged { existing: Usd, asked: Usd },
    #[error("a child of {asked} exceeds its parent's {parent}")]
    ExceedsParent { parent: Usd, asked: Usd },
    #[error("nested caps go at most three levels deep")]
    TooDeep,
    /// The outcome may be unknown: a commit can succeed and its answer be lost, so a creation or a close may have happened.
    /// From `close` it may also be a scope that did close, with a total too large to state. Asking again with the same key
    /// and limit is safe either way, and finds what is there.
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
}

#[cfg(any(feature = "pg", feature = "fakes"))]
impl WorkError {
    /// The refusals a named child shares with a callback child.
    pub(crate) fn of_child(refused: NestError) -> WorkError {
        match refused {
            NestError::ExceedsParent { parent, asked } => WorkError::ExceedsParent { parent, asked },
            NestError::TooDeep => WorkError::TooDeep,
            NestError::Sealed { reason } => WorkError::Sealed { reason },
            NestError::Authority(failed) => WorkError::Authority(failed),
            NestError::Ledger(fault) => WorkError::Ledger(fault),
            // A named child's parent is a row, so "no cap to nest under" cannot be its answer.
            NestError::NotUnderCap => WorkError::Ledger(corrupt(Table::Meter)),
        }
    }
}
