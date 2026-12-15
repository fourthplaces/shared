//! What was spent: `Sum`, `Buckets`, `Parts`, `Charge`, and the less-used read types; plus the
//! app-side traits both ledgers implement.

use std::num::NonZeroU32;
use std::time::Duration;

use async_trait::async_trait;
use chrono::{DateTime, Utc};

use crate::errors::{LedgerFault, LifecycleError, ReadError, ReplayError, SetupError};
#[cfg(any(feature = "pg", feature = "fakes"))]
use crate::ids::{AllowanceId, MeterId};
use crate::ids::{
    AllowanceKey, AmbientPayer, AnyPayer, Cap, Day, DayCap, IdemKey, MeterState, PaidRef, Payer,
    ReplayId, ReservationId, WorkKey,
};
use crate::usd::{Hold, HoldKind, Usd};

/// The ONE derivation of a price (view `budget.reservation_charge`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Charge {
    /// Open; counted now.
    Held(Usd),
    /// Closed with a cost (provider-stated, or listed by `at_price`), a caller received the value;
    /// `free()` is `Stated(0)`, the only `Stated(0)`.
    Stated(Usd),
    /// Closed without a cost; counted at its hold, the honest upper bound. `bound` IS the hold the
    /// call was admitted under, so it is a `Hold`: compare it with the one you passed to `pay`.
    Unknown { bound: Hold },
    /// Completed with a cost (0 for free) but the caller dropped before receiving the value.
    Unclaimed(Usd),
    /// Never sent: $0, provably.
    Voided,
    /// A recorded replay of a past call, outside real money.
    Replayed(Usd),
}

/// A lower bound on what was spent: what the providers stated and the caller left unclaimed, with
/// calls still open or unknown NOT in it. Not a total, so it is not a `Usd`: it has no `Display`
/// and no `Add`, and nothing takes it where a `Usd` is wanted. The number is `.at_least()`, said
/// where it is read.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Floor(Usd);

impl Floor {
    pub fn at_least(self) -> Usd {
        self.0
    }
}

/// An upper bound: the floor plus every open and unknown call at its hold. Also the number
/// admission counts against a cap, which is NOT what was spent. Same shape as `Floor`: no
/// `Display`, no `Add`, not a `Usd`; the number is `.at_most()`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Ceiling(Usd);

impl Ceiling {
    pub fn at_most(self) -> Usd {
        self.0
    }
}

impl Ceiling {
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn new(u: Usd) -> Ceiling {
        Ceiling(u)
    }
}

#[cfg(feature = "contract-suite")]
impl Floor {
    pub(crate) fn new(u: Usd) -> Floor {
        Floor(u)
    }
}

#[cfg(feature = "contract-suite")]
impl Sum {
    /// For the suite's assertions: the pair as plain numbers.
    pub(crate) fn bounds_usd(self) -> (Usd, Usd) {
        let (f, c) = self.bounds();
        (f.at_least(), c.at_most())
    }
}

/// ONE honest sum; replayed and voided are in no number. `listed` is the part of the money that
/// is a LIST PRICE the organ asserted, INSIDE total / floor, never added to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Sum {
    /// Every call closed with a cost: nothing open, nothing unknown. `total - listed` is what
    /// providers stated.
    Final { total: Usd, listed: Usd },
    /// `floor` = stated (listed included) + unclaimed; `ceiling` = floor + unknown_bound + held:
    /// a true upper bound.
    Open {
        floor: Floor,
        ceiling: Ceiling,
        listed: Usd,
        open_calls: u64,
        unknown_calls: u64,
    },
}

impl Sum {
    /// `Final` = (total, total); `Open` = (floor, ceiling). Typed, so the pair cannot be read as
    /// two totals.
    pub fn bounds(self) -> (Floor, Ceiling) {
        match self {
            Sum::Final { total, .. } => (Floor(total), Ceiling(total)),
            Sum::Open { floor, ceiling, .. } => (floor, ceiling),
        }
    }

    /// The total, only when it is exact: `Final`. An `Open` sum has no total.
    pub fn exact(self) -> Option<Usd> {
        match self {
            Sum::Final { total, .. } => Some(total),
            Sum::Open { .. } => None,
        }
    }

    pub fn listed(self) -> Usd {
        match self {
            Sum::Final { listed, .. } | Sum::Open { listed, .. } => listed,
        }
    }

    /// True only for `Final` with `listed == ZERO`: nothing open, nothing unknown, nothing
    /// assumed from a list price.
    pub fn is_confirmed(self) -> bool {
        matches!(self, Sum::Final { listed, .. } if listed == Usd::ZERO)
    }
}

/// Exclusive: one row, one bucket, by charge. The breakdown, named so it is never mistaken for a
/// total. `listed_calls` and `listed` are OVERLAYS, not buckets.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Parts {
    pub stated: Usd,
    pub stated_calls: u64,
    pub unclaimed: Usd,
    pub unclaimed_calls: u64,
    pub free_calls: u64,
    pub unknown_bound: Usd,
    pub unknown_calls: u64,
    /// Overlay count of `unknown_calls` whose `ended = 'lost'` (abandoned/swept while in-flight,
    /// so a late settlement may still arrive). The other `unknown_calls` already returned
    /// (`ended IN ('ok', 'err')`) and dropped their ticket.
    pub unknown_lost_calls: u64,
    pub held: Usd,
    pub held_calls: u64,
    pub replayed: Usd,
    pub replayed_calls: u64,
    pub voided_calls: u64,
    pub reservations: u64,
    pub overrun: Usd,
    pub listed_calls: u64,
    pub listed: Usd,
}

impl Parts {
    #[cfg(feature = "fakes")]
    pub(crate) const ZERO: Parts = Parts {
        stated: Usd::ZERO,
        stated_calls: 0,
        unclaimed: Usd::ZERO,
        unclaimed_calls: 0,
        free_calls: 0,
        unknown_bound: Usd::ZERO,
        unknown_calls: 0,
        unknown_lost_calls: 0,
        held: Usd::ZERO,
        held_calls: 0,
        replayed: Usd::ZERO,
        replayed_calls: 0,
        voided_calls: 0,
        reservations: 0,
        overrun: Usd::ZERO,
        listed_calls: 0,
        listed: Usd::ZERO,
    };
}

/// Fields are PRIVATE: a field read is a silent wrong total. The one total is `sum()`; the
/// breakdown is `parts()`. The sums are computed ONCE, when the parts are checked to fit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Buckets {
    parts: Parts,
    floor: Usd,
    ceiling: Usd,
    unconfirmed: Usd,
}

impl Buckets {
    /// `None` when the parts cannot be summed (a corrupt row).
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn from_parts(p: Parts) -> Option<Buckets> {
        let floor = p.stated.checked_add(p.unclaimed)?;
        let unconfirmed = p.unknown_bound.checked_add(p.held)?;
        let ceiling = floor.checked_add(unconfirmed)?;
        Some(Buckets {
            parts: p,
            floor,
            ceiling,
            unconfirmed,
        })
    }

    pub fn sum(&self) -> Sum {
        let p = &self.parts;
        if p.held_calls == 0 && p.unknown_calls == 0 {
            return Sum::Final {
                total: self.floor,
                listed: p.listed,
            };
        }
        Sum::Open {
            floor: Floor(self.floor),
            ceiling: Ceiling(self.ceiling),
            listed: p.listed,
            open_calls: p.held_calls,
            unknown_calls: p.unknown_calls,
        }
    }

    pub fn parts(&self) -> Parts {
        self.parts
    }

    /// The counted number admission uses: floor + unknown bound + held.
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) fn counted(&self) -> Usd {
        self.ceiling
    }
}

/// The kind is of the FIRST overrunning hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OverrunRecord {
    pub at: DateTime<Utc>,
    pub kind: HoldKind,
    pub excess: Usd,
}

/// The three things money is counted against, named once for `spend`, `admission` and `audit`.
/// Both kinds of cap are named by the key the app already holds; a cap's stored id is derived from
/// it inside budget.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Scope {
    Allowance(AllowanceKey),
    /// The root cap AND every nested cap under it: the figure `Capped.cap_spent` carries.
    Cap(WorkKey),
    /// Ambient AND capped-route rows of that payer on that day.
    PayerDay { payer: AnyPayer, day: Day },
}

/// What the ledgers read over, in the ids they store (a public `Scope` resolved through its key).
/// A NESTED cap has no key, so only this form can name one: the contract suite reads nested caps
/// through it, the app cannot.
#[cfg(any(feature = "pg", feature = "fakes"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Counted {
    Allowance(AllowanceId),
    /// A cap and every cap below it.
    Meter(MeterId),
    PayerDay(AnyPayer, Day),
}

#[cfg(any(feature = "pg", feature = "fakes"))]
impl Scope {
    /// The stored-id form, and the refusal that names what the caller asked for when its row is
    /// not there.
    pub(crate) fn resolve(self) -> (Counted, ReadError) {
        match self {
            Scope::Allowance(k) => (
                Counted::Allowance(k.allowance()),
                ReadError::AllowanceNotOpen(k),
            ),
            Scope::Cap(k) => (Counted::Meter(k.meter()), ReadError::CapNotOpen(k)),
            Scope::PayerDay { payer, day } => (
                Counted::PayerDay(payer, day),
                ReadError::UnknownPayer(payer),
            ),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Admission {
    /// What admission weighs a new hold against: spent + every open and unknown hold, an upper
    /// bound on spend. Typed `Ceiling` so it cannot be shown as what was spent.
    pub counted: Ceiling,
    /// Open + Unknown holds.
    pub unconfirmed: Usd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CounterKind {
    Counted,
    Unconfirmed,
}

/// One stored counter that disagrees with its recomputation from rows. `audit` returns the empty
/// list when every counter agrees.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Drift {
    pub counter: CounterKind,
    pub stored: Usd,
    pub recomputed: Usd,
}

/// Opaque, bound to the query that made it (the `older_than` it paged under): another is
/// `CursorMismatch`. Keyset order (created_at, id). Only an engine writes a position into one, so
/// without an engine it holds nothing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Cursor {
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) older_than: Duration,
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) created_at: DateTime<Utc>,
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub(crate) id: uuid::Uuid,
}

/// One page of a keyset listing: `after` is the previous page's `next`, `None` for the first.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Page {
    pub limit: NonZeroU32,
    pub after: Option<Cursor>,
}

/// The instant `age` before `now`: rows created at or before it are old enough. `None` when that
/// instant falls before the earliest one a `timestamptz` column can hold (4713 BC) or before the
/// earliest a chrono instant can: no row is that old, so the sweep matches nothing. That is a real
/// answer about the ledger, not a fault of it and not a corrupt row.
#[cfg(any(feature = "pg", feature = "fakes"))]
pub(crate) fn sweep_cutoff(age: Duration, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let age = match chrono::Duration::from_std(age) {
        Ok(age) => age,
        // An age past chrono's own duration range reaches before every instant.
        Err(chrono::OutOfRangeError { .. }) => return None,
    };
    let cut = now.checked_sub_signed(age)?;
    let earliest = chrono::NaiveDate::from_ymd_opt(-4712, 1, 1)?
        .and_hms_opt(0, 0, 0)?
        .and_utc();
    (cut >= earliest).then_some(cut)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Remaining {
    Unlimited,
    Left(Usd),
    Over(Usd),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Today {
    pub day: Day,
    /// All periods for this calendar day combined: use for the display of historical spending.
    pub buckets: Buckets,
    /// The active period's counted number (ceiling): what admission weighs new holds against.
    pub(crate) counted_this_period: Usd,
    pub cap: DayCap,
    /// The next UTC midnight, also for `Unmetered`.
    pub resets_at: DateTime<Utc>,
    pub overrun_meters: u64,
    pub ambient_overrun: Usd,
}

impl Today {
    /// `buckets.sum()` is what was SPENT; `remaining()` is against the COUNTED number of the
    /// active period (in-flight and Unknown holds included), the one admission uses.
    pub fn remaining(&self) -> Remaining {
        match self.cap {
            DayCap::Unmetered => Remaining::Unlimited,
            DayCap::Limited(cap) => headroom(cap, self.counted_this_period),
        }
    }
}

/// An allowance's cap after every grant, against the number admission counts: what `Reads::room`
/// answers. It speaks for the allowance alone; a cap's own max and the payer's day cap can still
/// refuse a hold this says fits (`Today::remaining` is the payer's side of the same question).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Room {
    /// The sum of every grant, the figure `Exhausted.cap` carries for `Limit::Allowance`.
    pub cap: Usd,
    /// What admission weighs a new hold against, the figure `Reads::admission` returns for the
    /// same allowance.
    pub counted: Ceiling,
}

impl Room {
    /// `Left` or `Over`, never `Unlimited`: an allowance cannot exist without its opening grant, so
    /// it always has a number. Same arithmetic as `Today::remaining` (one function, `headroom`).
    pub fn remaining(&self) -> Remaining {
        headroom(self.cap, self.counted.at_most())
    }
}

/// The one place a cap and a counted number become `Left` or `Over`.
fn headroom(cap: Usd, counted: Usd) -> Remaining {
    if counted <= cap {
        Remaining::Left(cap.distance(counted))
    } else {
        Remaining::Over(counted.distance(cap))
    }
}

/// `next_utc_reset` ported verbatim from v1 (`modules/budget/src/lib.rs:709-720@d0a1d1260`):
/// midnight UTC, today if still ahead, tomorrow otherwise.
#[cfg(any(feature = "pg", feature = "fakes"))]
pub(crate) fn next_utc_reset(now: DateTime<Utc>) -> DateTime<Utc> {
    let today_midnight = now.date_naive().and_time(chrono::NaiveTime::MIN).and_utc();
    if today_midnight > now {
        today_midnight
    } else {
        today_midnight + chrono::Duration::days(1)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReplayTo {
    Cap(WorkKey),
    Ambient(AmbientPayer),
}

/// Whether this call changed anything: `Now` it did, `Already` the ledger already held exactly
/// this (a payer created on purpose, a cap sealed by an earlier call; the FIRST seal's reason
/// stays). One two-valued answer, so there is one word for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Applied {
    Now,
    Already,
}

/// One root cap a sweep may want to end: the attempt's `WorkKey` (the app registered the attempt's
/// liveness under `WorkKey::from(attempt_id).uuid()`) and whether it is sealed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Stale {
    pub key: WorkKey,
    pub state: MeterState,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct StaleMeters {
    pub meters: Vec<Stale>,
    /// `None` is exactly "no more pages".
    pub next: Option<Cursor>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Abandon<'a> {
    /// The listed ROOT caps' families (nested caps included): every open hold older than the
    /// floor, whatever the cap's state, closed Unknown. It cannot be wrong for money (Rule U),
    /// only for what a keyed retry is told; the floor must exceed the longest call.
    Caps(&'a [WorkKey]),
    /// Every payer's open capless holds older than the floor.
    Ambient,
}

/// `more` is true iff rows actually closed == limit. Concurrently locked rows are skipped
/// (`SKIP LOCKED`) rather than waited on, so `more == false` means fewer than `limit` unlocked
/// rows were eligible during this call.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct AbandonedSweep {
    pub closed: u64,
    pub held: Usd,
    pub more: bool,
}

/// The current cap, also on an idempotent replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Granted {
    pub cap_now: Usd,
}

#[async_trait]
pub trait Admin: Send + Sync {
    /// Idempotent on the same cap; another cap is `SetupError::CapConflict`, nothing written. A
    /// workspace-shaped payer appears here, on purpose and with its cap.
    async fn create_payer(&self, p: Payer, cap: DayCap) -> Result<Applied, SetupError>;
    /// Never creates (`UnknownPayer`); lowering below spend is legal; applies to the next reserve.
    async fn set_day_cap(&self, p: AnyPayer, cap: DayCap) -> Result<(), SetupError>;
    /// INSERT only; same key+amount Ok (key scope: per allowance); other amount `KeyConflict`;
    /// money is only ever added; an allowance never opened is `AllowanceNotOpen`.
    async fn grant(&self, a: &AllowanceKey, add: Cap, key: IdemKey) -> Result<Granted, SetupError>;
}

/// The app's crash bookkeeping, never money.
#[async_trait]
pub trait Sweeps: Send + Sync {
    /// Sealed as `Swept`; already sealed is `Already` (the FIRST reason stays); a nested or unknown
    /// cap is `CapNotOpen`; open holds are left open.
    /// Named work is `NamedWork` here, sealed or not: it ends by its own close. Its holds stay in
    /// `stale_open_meters` and `close_abandoned`.
    async fn seal_swept(&self, cap: &WorkKey) -> Result<Applied, LifecycleError>;
    async fn stale_open_meters(
        &self,
        older_than: Duration,
        page: Page,
    ) -> Result<StaleMeters, ReadError>;
    /// Closes up to `limit` eligible open holds older than `older_than` as `Unknown`, oldest first.
    /// Concurrently locked rows are skipped (`SKIP LOCKED`) so multiple replicas can sweep without
    /// blocking each other or live settles.
    async fn close_abandoned(
        &self,
        t: Abandon<'_>,
        older_than: Duration,
        limit: NonZeroU32,
    ) -> Result<AbandonedSweep, LedgerFault>;
}

/// Timeless ledger reads: no locks, statement-level snapshot, no clock required, never polled
/// except `admission`.
#[async_trait]
pub trait Reads: Send + Sync {
    /// Row-derived, ONE aggregate; an unopened scope fails the call (use `spend_each` to
    /// tolerate). A cap means its whole FAMILY (itself and every nested cap below it): there is no
    /// read of a cap's own rows that a root could be mistaken for.
    async fn spend(&self, of: Scope) -> Result<Buckets, ReadError>;
    /// One statement for N keys; each key is that cap's whole family, as in `spend`. One entry per
    /// key, same order and length; `None` = that cap was never opened (never a zero).
    async fn spend_each(
        &self,
        caps: &[WorkKey],
    ) -> Result<Vec<(WorkKey, Option<Buckets>)>, LedgerFault>;
    /// The admission number, NOT spend; the only hot read.
    async fn admission(&self, of: Scope) -> Result<Admission, ReadError>;
    /// An allowance's cap after every grant, and the counted number against it: the room left to
    /// spend, without a refusal to learn it from. An allowance never opened is `AllowanceNotOpen`.
    async fn room(&self, of: &AllowanceKey) -> Result<Room, ReadError>;
    /// `None` = never overran.
    async fn overrun(&self, cap: &WorkKey) -> Result<Option<OverrunRecord>, ReadError>;
    /// Recomputes the stored counters from rows; empty = every counter agrees.
    async fn audit(&self, of: Scope) -> Result<Vec<Drift>, ReadError>;
    /// The reservation IDs of named work and its descendants, ordered by creation time and ID.
    /// The keys are those used with Allowance::work and successive Work::cap calls. This snapshot
    /// includes open, voided and replayed rows. None means this work was never opened.
    async fn work_reservations(&self, root: WorkKey, children: &[WorkKey]) -> Result<Option<Vec<ReservationId>>, LedgerFault>;
    /// Row-derived spend of named work (root or a nested `Work::cap` child path) and its descendants.
    /// The keys are those used with `Allowance::work` and successive `Work::cap` calls. `None` means this work was never opened.
    async fn work_spend(&self, root: WorkKey, children: &[WorkKey]) -> Result<Option<Buckets>, ReadError>;
    /// One per id, same order and length; `None` = never issued (never a zero).
    async fn cost_of(&self, ids: &[ReservationId]) -> Result<Vec<Option<Charge>>, LedgerFault>;
}

/// Clock-dependent payer-day reads: separated from [`Reads`] so callers inspecting saved caps or
/// allowances never need a clock or payer-day state.
#[async_trait]
pub trait DayReads: Send + Sync {
    /// Use this, not `Scope::PayerDay`, so the ledger's clock picks the day.
    async fn today(&self, p: AnyPayer) -> Result<Today, ReadError>;
}

/// A recorded replay of a past call is a record, not a settlement; it cannot move a counter.
#[async_trait]
pub trait ReplayLedger: Send + Sync {
    /// Same id and amount returns the same `PaidRef`; a real reservation id, or another amount:
    /// `Conflict`.
    async fn record_replay(
        &self,
        id: ReplayId,
        to: ReplayTo,
        recorded: Usd,
    ) -> Result<PaidRef, ReplayError>;
}
