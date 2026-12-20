//! The crate-private mechanism: what `pay`, the fake and the Postgres ledger all speak. Nothing
//! here is nameable outside the crate (contract section 2: no ticket, attempt or engine type escapes).

use async_trait::async_trait;
use uuid::Uuid;

use crate::authority::Authority;
use crate::errors::{
    AllowanceError, AuthorityFailed, CapError, Exhausted, LedgerFault, Misuse, NestError, WorkError,
};
use crate::ids::{
    AllowanceId, AllowanceKey, AmbientPayer, MeterId, PaidRef, Payer, ReservationId, SealReason,
    WorkKey,
};
use crate::reads::{Charge, Sum};
use crate::usd::{Hold, Usd};

/// A route's OWNER (Rule I) is `(payer, Option<allowance>)`: ambient is `(p, None)`; a cap is
/// `(the allowance's payer, Some(the allowance of the meter))`. A root cap, its nested caps and
/// every other attempt of the same allowance are one owner, so a key retried by a later attempt
/// is a replay. `Cap` is built only by `Allowance::with_work` and `Spend::with_cap`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Route {
    Ambient(AmbientPayer),
    Cap(MeterId),
}

/// Identity only; never serialized.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Ticket {
    pub paid_ref: PaidRef,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Admitted {
    pub ticket: Ticket,
    pub held: Usd,
}

/// Refusals are values (R15). `Replayed` NEVER hands out dispatch permission and carries no
/// ticket.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Reserve {
    Admitted(Admitted),
    Replayed(Replay),
    Exhausted(Exhausted),
    Sealed(SealReason),
    /// Refused before any money lock, and no row was written.
    NoAuthority(AuthorityFailed),
}

/// Where a call is weighed against each limit it meets. A plain call is weighed at the limit itself; a call made inside a started
/// job (`Spend::with_room`) may pass the allowance's limit by the app's one overshoot, and is not stopped by
/// an earlier overrun, because that would end a job half done: the excess is already counted, so the overshoot bounds it. A nested cap is
/// weighed at its own limit either way, because it is the share the job handed to one piece of its work, not a limit of the job's own.
/// One rule with one parameter, not a second admission path: `AtTheLimit` is `PastTheLimitBy(0)` except for the overrun stop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Weighed {
    AtTheLimit,
    PastTheLimitBy(Usd),
}

impl Weighed {
    /// How far past the allowance's limit a call may go; `None` for a call weighed at the limit. The Postgres
    /// function takes this as `p_past`, and hands it to the allowance only.
    pub(crate) fn past(self) -> Option<Usd> {
        match self {
            Weighed::AtTheLimit => None,
            Weighed::PastTheLimitBy(by) => Some(by),
        }
    }
}

/// What the admission decision says about one hold: room at every level, the first limit the call would pass, or a cap that already
/// ended. `reserve` acts on it (it books the hold on `Room`); `room_for` only reports it, so the two cannot disagree about the same
/// hold, because both ask one function (the fake's `State::verdict`, Postgres's `budget.admission_verdict`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Fit {
    Room,
    Exhausted(Exhausted),
    Sealed(SealReason),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Replay {
    pub paid_ref: PaidRef,
    pub charge: Charge,
    /// `None` exactly for Held and Voided (a row with no call behind it) and Replayed.
    pub ended: Option<Ended>,
    /// The row's hold; `None` exactly for a recorded replay, which was never held (held 0, no
    /// `hold_kind`). A replayed key reads `Prior` through it when the charge itself has no hold.
    pub hold: Option<Hold>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Returned {
    Ok,
    Err,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Ended {
    Returned(Returned),
    /// No result was recorded: a sweep closed it, a panic, an abort, a migrated row.
    Lost,
}

/// `Unreceived` settles as `Unclaimed`, at any cost including 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Delivery {
    Received,
    Unreceived,
}

/// No Default: a call's cost and result are never omitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Actual {
    /// `cost` 0 is `free()`; `listed` is `at_price`; a stated settle can never be Lost.
    Stated {
        cost: Usd,
        listed: bool,
        delivery: Delivery,
        returned: Returned,
    },
    /// From `unknown()` (which includes `stated(ZERO)`), a panic or an abort. bound = the hold.
    Unknown { ended: Ended },
}

/// A per-CALL nonce, minted inside `pay`/`pay_once`; not Clone, not constructible from a key.
#[derive(Debug)]
pub(crate) struct Attempt(Uuid);

impl Attempt {
    pub(crate) fn new() -> Attempt {
        Attempt(Uuid::new_v4())
    }
}

/// "Provably $0" is a type, and so is WHO may say it: only the attempt that wrote the row (or
/// that finds no row). ONE constructor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct NotSent {
    attempt: Uuid,
}

impl NotSent {
    pub(crate) fn by_attempt(a: &Attempt) -> NotSent {
        NotSent { attempt: a.0 }
    }

    pub(crate) fn attempt(&self) -> Uuid {
        self.attempt
    }
}

/// The outbox item. `NotSent` travels with the Void, so a re-submitted void is exactly as
/// entitled as the first attempt, and exactly as guarded.
#[derive(Debug, Clone)]
pub(crate) enum PendingClose {
    Settle {
        ticket: Ticket,
        actual: Actual,
    },
    Void {
        id: ReservationId,
        hold: Hold,
        route: Route,
        proof: NotSent,
    },
    /// A `with_work` or `with_cap` end whose seal met a fault: re-submitted until the ledger answers. The seal
    /// is idempotent, so a repeat is harmless.
    Seal {
        meter: MeterId,
    },
}

/// What a closed row cost, as the row states it. An Unknown close states NO amount: it is counted at
/// its hold, and the hold is not a cost, so it is never flattened to a `Usd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Charged {
    Amount(Usd),
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Settlement {
    Closed { held: Usd, charged: Charged },
    Corrected { was_unknown_at: Usd, charged: Usd },
    AlreadyClosed { charged: Charged },
}

/// The figure a committed seal read. A family's total can exceed what one `Usd` holds (the counters
/// are exact sums), and that is a fact about the money, not a reason to leave the meter unsealed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SealedRead {
    Sum(Sum),
    /// Sealed all the same, and no retry can change this: the figure does not fit a `Usd`.
    Unsayable(LedgerFault),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Voided {
    Released { held: Usd },
    Tombstoned,
    AlreadyClosed,
    NotYours,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ReserveError {
    /// UnknownPayer / KeyOwnedElsewhere only; `KeyIsReplay` is built by `pay_once` from a `Replay`
    /// whose charge is `Replayed`. A route naming a cap row that is not there is the ledger
    /// lying (a cap is only ever opened by budget), so it is `Ledger(Bug)`, not misuse.
    Misuse(Misuse),
    Ledger(LedgerFault),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SettleError {
    UnknownReservation(ReservationId),
    /// A final row met a different settle. `attempted` is the whole settle that was refused: an
    /// Unknown settle states no amount, so it is not flattened to a `Usd`.
    Conflict {
        reservation: ReservationId,
        charged: Usd,
        attempted: Actual,
    },
    Ledger(LedgerFault),
}

#[async_trait]
pub(crate) trait Engine: Send + Sync + 'static {
    /// `authority`: the worker a named-work Spend belongs to, checked in the same atomic step as the reservation.
    /// `None` is a callback or ambient Spend, whose reserve stays ONE autocommit statement.
    async fn reserve(
        &self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        attempt: &Attempt,
        weighed: Weighed,
        authority: Option<&Authority>,
    ) -> Result<Reserve, ReserveError>;

    /// ONE read: would a call of `hold` be admitted right now, at every limit this route has? Always weighed at the limit, never with an
    /// overshoot: a start check is strict even inside a started job. It takes no lock and writes nothing,
    /// not even the payer's row for today, so a start check can never hold a writer up and leaves the ledger as it found it. A route
    /// the ledger does not know is `Misuse(UnknownPayer)` or a fault, as for `reserve`.
    async fn room_for(&self, hold: Hold, route: &Route) -> Result<Fit, ReserveError>;

    /// ONE autocommit insert under the root of `meter`: the first daily-limit refusal of named work, as it was decided. A refusal
    /// is a record of what happened, not a purchase, so like `settle` this takes no authority. A later refusal changes nothing.
    async fn keep_daily_limit_refusal(
        &self,
        meter: MeterId,
        refused: Exhausted,
    ) -> Result<(), LedgerFault>;

    /// ONE read: the refusal kept for the root of `meter`. `None` is nothing kept yet; a meter the ledger does not know is a fault.
    async fn reservation_ids(&self, meter: MeterId) -> Result<Option<Vec<ReservationId>>, LedgerFault>;
    async fn daily_limit_refusal(&self, meter: MeterId) -> Result<Option<Exhausted>, LedgerFault>;

    async fn settle(&self, t: &Ticket, actual: Actual) -> Result<Settlement, SettleError>;

    async fn void(
        &self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        proof: NotSent,
    ) -> Result<Voided, LedgerFault>;

    /// ONE autocommit statement (plus one read on a replay): the allowance and its opening grant.
    async fn open_allowance(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        cap: Usd,
    ) -> Result<AllowanceId, AllowanceError>;

    /// ONE statement: open a soft allocation (`is_soft = TRUE`). The first call inserts it; every
    /// later call with the same payer and opening amount is `Ok`. A key already opened as a hard
    /// cap is `ModeConflict { existing_soft: false }` (and vice versa). `NumbersChanged` when the
    /// opening amount changed. Never a hard stop at the target.
    async fn open_allocation(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
    ) -> Result<AllowanceId, AllowanceError>;

    /// ONE read: `true` when the meter's allowance is a soft allocation and its committed spend
    /// (settled charges plus closed `Unknown` bounds per Rule U, excluding open holds with
    /// `charge IS NULL`) has reached the opening amount. `false` for a hard allowance.
    /// A meter the ledger does not know is a fault.
    async fn should_wind_down(&self, meter: MeterId) -> Result<bool, LedgerFault>;

    /// ONE autocommit insert: the root cap of one attempt.
    async fn open_cap(&self, allowance: AllowanceId, key: &WorkKey) -> Result<MeterId, CapError>;

    /// ONE autocommit insert under `FOR SHARE` of the parent: a nested cap. With an `authority`, the same insert
    /// inside the checked transaction.
    async fn open_nested(
        &self,
        parent: MeterId,
        cap: Usd,
        authority: Option<&Authority>,
    ) -> Result<MeterId, NestError>;

    /// The root of named work: created the first time, found every time after, closed or not.
    async fn open_work(
        &self,
        allowance: AllowanceId,
        key: &WorkKey,
        authority: &Authority,
    ) -> Result<MeterId, WorkError>;

    /// A named child of `parent`: created the first time; after that, found only with its original `limit`.
    async fn open_named_cap(
        &self,
        parent: MeterId,
        key: &WorkKey,
        limit: Usd,
        authority: &Authority,
    ) -> Result<MeterId, WorkError>;

    /// `seal` under a checked authority, with no outbox behind it: a retry that was not this caller's would close
    /// funding with no one's authority. After a `WorkError::Ledger` the seal may or may not have committed, and the
    /// caller asks again, which is safe either way.
    async fn close_work(
        &self,
        meter: MeterId,
        authority: &Authority,
    ) -> Result<SealedRead, WorkError>;

    /// Seals the meter and every meter below it `Finished`, under their locks, and reads the
    /// family `Sum` under the same locks. Idempotent: a meter a sweep already sealed keeps its
    /// FIRST reason and the `Sum` is still read. `Err` means the seal did NOT commit (the outbox
    /// retries it); an `Ok` is a committed seal, whatever the figure turned out to be.
    async fn seal(&self, meter: MeterId) -> Result<SealedRead, LedgerFault>;
}
