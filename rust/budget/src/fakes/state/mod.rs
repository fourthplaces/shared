//! The fake's state and its synchronous critical sections. One function here is one critical
//! section, mirroring one Postgres function call. It enforces every CHECK of Storage in code
//! (`check_shapes`) and implements tombstones, replays, the owner check, the attempt-guarded void
//! and reserve's insert-decides-counters rule exactly as Pg: a fake looser than the schema is the
//! lie the suite exists to catch.

use std::collections::BTreeMap;

use chrono::{DateTime, Utc};
use uuid::Uuid;

use crate::engine::{
    Actual, Admitted, Charged, Delivery, Ended, Fit, Weighed, NotSent, Replay, Reserve, ReserveError,
    Returned, Route, SettleError, Settlement, Ticket, Voided,
};
use crate::authority::{foreign, Authority, Kind};
use crate::errors::{AuthorityFailed, corrupt, Exhausted, LedgerFault, Limit, Misuse, Table};
use crate::ids::{
    AllowanceId, AnyPayer, Day, DayCap, LineId, MeterId, MeterState, PaidRef, Payer,
    ReservationId, SealReason, WorkKey,
};
use crate::reads::{
    next_utc_reset, sweep_cutoff, Abandon, AbandonedSweep, Admission, Buckets, Charge,
    CounterKind, Cursor, Drift, OverrunRecord, Page, Parts, Stale, StaleMeters, Today,
};
use crate::usd::{Hold, HoldKind, Usd};

mod caps;
#[macro_use]
mod check;
mod reads;
mod sweeps;
mod wallet;

/// The stored charge of a row; `None` on the row means open.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StoredCharge {
    Stated,
    Unknown,
    Unclaimed,
    Voided,
    Replayed,
}

/// How the call a row stands for ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StoredEnded {
    Ok,
    Err,
    Lost,
}

/// One row = one paid call attempt, closed exactly once. The fake's own storage, in the typed ids
/// the engine speaks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) id: ReservationId,
    pub(crate) payer: Uuid,
    pub(crate) allowance: Option<AllowanceId>,
    pub(crate) meter: Option<MeterId>,
    pub(crate) day: Day,
    pub(crate) held: Usd,
    pub(crate) hold_kind: Option<HoldKind>,
    pub(crate) attempt: Option<Uuid>,
    pub(crate) charge: Option<StoredCharge>,
    pub(crate) charged: Option<Usd>,
    pub(crate) ended: Option<StoredEnded>,
    pub(crate) listed: Option<bool>,
    pub(crate) recorded: Option<Usd>,
    pub(crate) created_at: DateTime<Utc>,
    pub(crate) settled_at: Option<DateTime<Utc>>,
}

/// What a test reads back of a row. The allowance and cap ids are plain uuids: the typed ids are
/// budget's own (a cap is named to the app by its key), so a test compares them with a stored id
/// and cannot hand one back to the ledger.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReservationRow {
    pub id: ReservationId,
    pub payer: Uuid,
    pub allowance: Option<Uuid>,
    pub meter: Option<Uuid>,
    pub day: Day,
    pub held: Usd,
    pub hold_kind: Option<HoldKind>,
    pub attempt: Option<Uuid>,
    pub charge: Option<StoredCharge>,
    pub charged: Option<Usd>,
    pub ended: Option<StoredEnded>,
    pub listed: Option<bool>,
    pub recorded: Option<Usd>,
    pub created_at: DateTime<Utc>,
    pub settled_at: Option<DateTime<Utc>>,
}

impl From<&Row> for ReservationRow {
    fn from(r: &Row) -> Self {
        ReservationRow {
            id: r.id,
            payer: r.payer,
            allowance: r.allowance.map(AllowanceId::uuid),
            meter: r.meter.map(MeterId::uuid),
            day: r.day,
            held: r.held,
            hold_kind: r.hold_kind,
            attempt: r.attempt,
            charge: r.charge,
            charged: r.charged,
            ended: r.ended,
            listed: r.listed,
            recorded: r.recorded,
            created_at: r.created_at,
            settled_at: r.settled_at,
        }
    }
}

impl Row {
    /// The charged amount of a closed row; an open row has none, which a closed row must (CHECK).
    fn charged_or_corrupt(&self) -> Result<Usd, LedgerFault> {
        self.charged.ok_or_else(|| corrupt(Table::Reservation))
    }

    /// `counted` of one row: the one derivation of what a row weighs against a cap.
    pub(super) fn counted(&self) -> Result<Usd, LedgerFault> {
        match self.charge {
            None | Some(StoredCharge::Unknown) => Ok(self.held),
            Some(StoredCharge::Stated | StoredCharge::Unclaimed) => self.charged_or_corrupt(),
            Some(StoredCharge::Voided | StoredCharge::Replayed) => Ok(Usd::ZERO),
        }
    }

    pub(super) fn unconfirmed(&self) -> Usd {
        match self.charge {
            None | Some(StoredCharge::Unknown) => self.held,
            _ => Usd::ZERO,
        }
    }

    fn charge_view(&self) -> Result<Charge, LedgerFault> {
        Ok(match self.charge {
            None => Charge::Held(self.held),
            Some(StoredCharge::Stated) => Charge::Stated(self.charged_or_corrupt()?),
            Some(StoredCharge::Unclaimed) => Charge::Unclaimed(self.charged_or_corrupt()?),
            Some(StoredCharge::Unknown) => Charge::Unknown {
                bound: self
                    .hold_kind
                    .and_then(|kind| Hold::from_row(self.held, kind))
                    .ok_or_else(|| corrupt(Table::Reservation))?,
            },
            Some(StoredCharge::Voided) => Charge::Voided,
            Some(StoredCharge::Replayed) => {
                Charge::Replayed(self.recorded.ok_or_else(|| corrupt(Table::Reservation))?)
            }
        })
    }

    fn ended_view(&self) -> Option<Ended> {
        self.ended.map(|e| match e {
            StoredEnded::Ok => Ended::Returned(Returned::Ok),
            StoredEnded::Err => Ended::Returned(Returned::Err),
            StoredEnded::Lost => Ended::Lost,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Use {
    Ambient,
    Metered,
}

#[derive(Debug, Clone)]
struct PayerRow {
    use_kind: Use,
    cap: DayCap,
}

/// A counter column: Postgres `numeric(38,0)`, exact and far above any one `Usd`. The sum of many
/// maximal bills is a real, storable number; only a READ that wants it as a `Usd` refuses it.
type Count = i128;

/// One more digit than `numeric(38,0)` holds is SQLSTATE 22003 in Postgres; the fake says the same.
const COUNT_LIMIT: Count = 10_i128.pow(38);

/// `n + by`, refused as Postgres refuses a `numeric(38,0)` overflow.
fn grow(n: Count, by: Count, table: Table) -> Result<Count, LedgerFault> {
    match n.checked_add(by) {
        Some(v) if v.abs() < COUNT_LIMIT => Ok(v),
        _ => Err(LedgerFault::OutOfRange {
            table: table.name(),
        }),
    }
}

#[derive(Debug, Clone, Default)]
struct DayCounters {
    spent: Count,
    unconfirmed: Count,
    ambient_overrun: Count,
}

#[derive(Debug, Clone)]
struct GrantRow {
    add: Usd,
    key: Option<String>,
}

#[derive(Debug, Clone)]
struct AllowanceRow {
    payer: Payer,
    spent: Count,
    unconfirmed: Count,
    is_soft: bool,
    /// seq 1 is the opening grant.
    grants: Vec<GrantRow>,
}

impl AllowanceRow {
    fn cap(&self) -> Count {
        self.grants.iter().map(|g| Count::from(g.add.col())).sum()
    }
}

#[derive(Debug, Clone)]
struct MeterRow {
    opened_by: OpenedBy,
    allowance: AllowanceId,
    parent: Option<MeterId>,
    depth: u8,
    /// `None` for a root cap, which its allowance bounds.
    max: Option<Usd>,
    spent: Count,
    unconfirmed: Count,
    state: MeterState,
    /// Root caps only: the attempt's key, what a sweep hands the app's liveness check.
    work_key: Option<WorkKey>,
    overrun: Option<(DateTime<Utc>, HoldKind)>,
    overrun_excess: Count,
}

/// A counter read as a `Usd`: negative is a corrupt row, above `i64::MAX` is a total no `Usd` can
/// say (a typed fault, never a wrapped or clamped figure).
fn usd_in(n: Count, table: Table) -> Result<Usd, LedgerFault> {
    if n < 0 {
        return Err(corrupt(table));
    }
    match i64::try_from(n) {
        Ok(v) => Usd::from_col(v).ok_or_else(|| corrupt(table)),
        Err(_) => Err(LedgerFault::OutOfRange {
            table: table.name(),
        }),
    }
}

fn usd(n: Count) -> Result<Usd, LedgerFault> {
    usd_in(n, Table::Reservation)
}

#[derive(Default)]
pub(crate) struct State {
    authorities: BTreeMap<AuthorityId, Standing>,
    payers: BTreeMap<Uuid, PayerRow>,
    payer_days: BTreeMap<(Uuid, Day), DayCounters>,
    allowances: BTreeMap<AllowanceId, AllowanceRow>,
    meters: BTreeMap<MeterId, MeterRow>,
    rows: BTreeMap<ReservationId, Row>,
    /// One per root of named work, as `budget.day_refusal` holds them. The first one stands.
    day_refusals: BTreeMap<MeterId, Exhausted>,
    wallets: BTreeMap<Payer, wallet::WalletRow>,
    lines: BTreeMap<LineId, wallet::LineRow>,
}

/// Which lifetime a meter has, as `budget.meter.opened_by` says it. Fixed when the row is opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenedBy {
    Callback,
    Named,
}

/// One fake authority's name, unique across fakes, so a handle from one ledger means nothing to another.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct AuthorityId(Uuid);

impl AuthorityId {
    pub(crate) fn mint() -> AuthorityId {
        AuthorityId(Uuid::new_v4())
    }
}

/// What a test has made of one fake authority. Held here, under the state's mutex, so a check and the money change it
/// guards are one step, as they are one transaction on Postgres.
enum Standing {
    Current,
    Lost,
    Failing(String),
}

/// Who a route is, resolved: the derived payer, the allowance and the leaf meter if any.
struct Owner {
    payer: Uuid,
    leaf: Option<MeterId>,
    allowance: Option<AllowanceId>,
}

/// A refusal-or-fault of a reserve's pre-checks.
type ReserveResult = Result<Reserve, ReserveError>;

impl State {
    pub(crate) fn add_authority(&mut self, id: AuthorityId) {
        self.authorities.insert(id, Standing::Current);
    }

    pub(crate) fn lose_authority(&mut self, id: AuthorityId) {
        self.authorities.insert(id, Standing::Lost);
    }

    pub(crate) fn fail_authority(&mut self, id: AuthorityId, reason: &str) {
        self.authorities.insert(id, Standing::Failing(reason.to_owned()));
    }

    /// Called under the state's mutex, in the same critical section as the change it guards.
    pub(crate) fn authority_holds(&self, authority: &Authority) -> Result<(), AuthorityFailed> {
        let standing = match &authority.0 {
            Kind::Fake(id) => self.authorities.get(id),
            #[cfg(feature = "pg")]
            Kind::Postgres(_) => None,
        };
        match standing {
            Some(Standing::Current) => Ok(()),
            Some(Standing::Lost) => Err(AuthorityFailed::Lost),
            Some(Standing::Failing(reason)) => Err(AuthorityFailed::CheckFailed {
                reason: reason.clone(),
            }),
            None => Err(foreign()),
        }
    }

    pub(crate) fn declare_payer(&mut self, p: AnyPayer, cap: DayCap) {
        let use_kind = match p {
            AnyPayer::Capped(_) => Use::Metered,
            AnyPayer::Ambient(_) => Use::Ambient,
        };
        self.payers.insert(p.uuid(), PayerRow { use_kind, cap });
    }

    /// How many payer-day rows exist: the suite's way to see that a check created none.
    #[cfg(feature = "contract-suite")]
    pub(crate) fn payer_day_rows(&self) -> usize {
        self.payer_days.len()
    }

    pub(crate) fn rows_vec(&self) -> Vec<ReservationRow> {
        let mut v: Vec<_> = self.rows.values().collect();
        v.sort_by_key(|r| (r.created_at, r.id));
        v.into_iter().map(ReservationRow::from).collect()
    }

    fn meter(&self, m: MeterId) -> Result<&MeterRow, LedgerFault> {
        self.meters.get(&m).ok_or_else(|| corrupt(Table::Meter))
    }

    /// What `budget.meter_chain(m)[1]` is. The chain always holds `m`, so an empty one is a corrupt meter table.
    fn root_of_chain(&self, m: MeterId) -> Result<MeterId, LedgerFault> {
        self.chain_of(m)?.first().copied().ok_or_else(|| corrupt(Table::Meter))
    }

    pub(crate) fn keep_daily_limit_refusal(
        &mut self,
        m: MeterId,
        refused: Exhausted,
    ) -> Result<(), LedgerFault> {
        let root = self.root_of_chain(m)?;
        if self.meter(root)?.opened_by != OpenedBy::Named {
            return Err(corrupt(Table::DayRefusal));
        }
        self.day_refusals.entry(root).or_insert(refused);
        Ok(())
    }

    pub(crate) fn daily_limit_refusal(&self, m: MeterId) -> Result<Option<Exhausted>, LedgerFault> {
        Ok(self.day_refusals.get(&self.root_of_chain(m)?).copied())
    }

    fn meter_mut(&mut self, m: MeterId) -> Result<&mut MeterRow, LedgerFault> {
        self.meters.get_mut(&m).ok_or_else(|| corrupt(Table::Meter))
    }

    fn allowance_row(&self, a: AllowanceId) -> Result<&AllowanceRow, LedgerFault> {
        self.allowances
            .get(&a)
            .ok_or_else(|| corrupt(Table::Allowance))
    }

    fn allowance_mut(&mut self, a: AllowanceId) -> Result<&mut AllowanceRow, LedgerFault> {
        self.allowances
            .get_mut(&a)
            .ok_or_else(|| corrupt(Table::Allowance))
    }

    /// `true` when the meter's allowance is a soft allocation and its committed spend (settled
    /// charges plus permanent closed `Unknown` holds per Rule U, excluding transient open holds
    /// with `charge IS NULL`) has reached the opening amount. A missing meter or allowance is a
    /// fault.
    pub(crate) fn should_wind_down(&self, meter: MeterId) -> Result<bool, LedgerFault> {
        let m = self.meter(meter)?;
        let al = self.allowance_row(m.allowance)?;
        if !al.is_soft {
            return Ok(false);
        }
        let open_holds: Count = self
            .rows
            .values()
            .filter(|r| r.allowance == Some(m.allowance) && r.charge.is_none())
            .map(|r| Count::from(r.held.col()))
            .sum();
        Ok(al.spent - open_holds >= al.cap())
    }

    /// The meters from the root down to `leaf` (depth ascending): the lock order of a reserve.
    fn chain_of(&self, leaf: MeterId) -> Result<Vec<MeterId>, LedgerFault> {
        let mut chain = vec![leaf];
        let mut at = leaf;
        while let Some(parent) = self.meter(at)?.parent {
            chain.push(parent);
            at = parent;
        }
        chain.reverse();
        Ok(chain)
    }

    /// `m` and every meter below it.
    pub(super) fn family(&self, m: MeterId) -> Vec<MeterId> {
        let mut out = vec![m];
        let mut i = 0;
        while let Some(&at) = out.get(i) {
            out.extend(
                self.meters
                    .iter()
                    .filter(|(_, row)| row.parent == Some(at))
                    .map(|(id, _)| *id),
            );
            i += 1;
        }
        out
    }

    fn owner_of(&self, route: &Route) -> Result<Owner, ReserveError> {
        match route {
            Route::Ambient(p) => match self.payers.get(&p.uuid()) {
                Some(row) if row.use_kind == Use::Ambient => Ok(Owner {
                    payer: p.uuid(),
                    leaf: None,
                    allowance: None,
                }),
                _ => Err(ReserveError::Misuse(Misuse::UnknownPayer {
                    payer: p.uuid(),
                })),
            },
            Route::Cap(m) => {
                // Budget opens every cap row itself: a route naming a missing one is the ledger
                // lying, as `unknown_meter` is on Postgres.
                let row = self
                    .meters
                    .get(m)
                    .ok_or_else(|| ReserveError::Ledger(corrupt(Table::Meter)))?;
                let a = self
                    .allowance_row(row.allowance)
                    .map_err(ReserveError::Ledger)?;
                Ok(Owner {
                    payer: a.payer.uuid(),
                    leaf: Some(*m),
                    allowance: Some(row.allowance),
                })
            }
        }
    }

    fn replay_of(row: &Row) -> Result<Replay, LedgerFault> {
        Ok(Replay {
            paid_ref: PaidRef::new(row.id),
            charge: row.charge_view()?,
            ended: row.ended_view(),
            hold: row
                .hold_kind
                .and_then(|kind| Hold::from_row(row.held, kind)),
        })
    }

    /// Rule I: the row's OWNER is its immutable `(payer, allowance)`; a different owner is
    /// `KeyOwnedElsewhere`, with no row detail; the same owner is a replay.
    fn existing(&self, id: ReservationId, owner: &Owner) -> Option<ReserveResult> {
        let row = self.rows.get(&id)?;
        if row.payer != owner.payer || row.allowance != owner.allowance {
            return Some(Err(ReserveError::Misuse(Misuse::KeyOwnedElsewhere {
                key: id.uuid(),
            })));
        }
        Some(
            Self::replay_of(row)
                .map(Reserve::Replayed)
                .map_err(ReserveError::Ledger),
        )
    }

    /// Whether a call of `amount` fits at every limit `owner` has, and the first limit it would
    /// pass. It only reads. `today` is the payer's counters for the UTC day, handed in by the
    /// caller: `reserve` passes the row it has just created, and a caller that asks without
    /// buying passes whatever is there, `None` for a day on which the payer has made no call yet.
    /// `None` is a day with nothing spent, never a damaged ledger, so a start check on the first
    /// call of a day must not be refused as a ledger fault. `weighed` is where the call is weighed: the allowance's limit plus `past`,
    /// the payer's day and a nested cap at their own limits whatever `past` is, and an earlier overrun is a stop only for a call weighed
    /// at the limit (Postgres: `p_past`, and `budget.meter_verdict`, which is handed no `p_past`).
    fn verdict(
        &self,
        owner: &Owner,
        amount: Usd,
        today: Option<&DayCounters>,
        day: Day,
        weighed: Weighed,
    ) -> Result<Fit, ReserveError> {
        let led = ReserveError::Ledger;
        let a = Count::from(amount.col());
        let past: Count = weighed.past().map_or(0, |by| Count::from(by.col()));
        if let Some(leaf) = owner.leaf {
            let chain = self.chain_of(leaf).map_err(led)?;
            let leaf_row = self.meter(leaf).map_err(led)?;
            if let MeterState::Sealed(reason) = leaf_row.state {
                return Ok(Fit::Sealed(reason));
            }
            let al = self.allowance_row(leaf_row.allowance).map_err(led)?;
            let al_cap = usd(al.cap()).map_err(led)?;
            let full = |limit: Limit,
                        cap: Usd,
                        spent: Count,
                        unconfirmed: Count|
             -> Result<Fit, ReserveError> {
                Ok(Fit::Exhausted(Exhausted {
                    day,
                    limit,
                    cap,
                    settled: usd(spent - unconfirmed).map_err(ReserveError::Ledger)?,
                    unconfirmed: usd(unconfirmed).map_err(ReserveError::Ledger)?,
                    asked: amount,
                }))
            };
            // Overrun and Meter run leaf upward, so the cap closest to the call names the refusal.
            // For a soft allocation, overrun on the root meter (no parent) is a target overage,
            // not a stop: required work must continue. Named nested caps still enforce their limits.
            for m in chain.iter().rev() {
                let row = self.meter(*m).map_err(led)?;
                if row.overrun.is_some()
                    && weighed == Weighed::AtTheLimit
                    && !(al.is_soft && row.parent.is_none())
                {
                    return full(
                        Limit::Overrun,
                        row.max.unwrap_or(al_cap),
                        row.spent,
                        row.unconfirmed,
                    );
                }
            }
            for m in chain.iter().rev() {
                let row = self.meter(*m).map_err(led)?;
                if let Some(max) = row.max {
                    // A run's own cap is the share the run was handed: the job's overshoot is for the job's allowance only.
                    if row.spent + a > Count::from(max.col()) {
                        return full(Limit::Meter, max, row.spent, row.unconfirmed);
                    }
                }
            }
            // Soft allocations are targets, not hard stops: skip the allowance limit check.
            if !al.is_soft && al.spent + a > al.cap() + past {
                return full(Limit::Allowance, al_cap, al.spent, al.unconfirmed);
            }
        }
        let payer = self
            .payers
            .get(&owner.payer)
            .ok_or_else(|| led(corrupt(Table::Payer)))?;
        if let DayCap::Limited(cap) = payer.cap {
            let nothing_yet = DayCounters::default();
            let d = today.unwrap_or(&nothing_yet);
            let carried = self.outstanding_purchases(owner.payer, day, true);
            if d.spent + carried + a > Count::from(cap.col()) {
                return Ok(Fit::Exhausted(Exhausted {
                    day,
                    limit: Limit::PayerDay,
                    cap,
                    settled: usd(d.spent - d.unconfirmed).map_err(led)?,
                    unconfirmed: usd(d.unconfirmed + carried).map_err(led)?,
                    asked: amount,
                }));
            }
        }
        Ok(Fit::Room)
    }

    fn outstanding_purchases(&self, payer: Uuid, day: Day, include_future: bool) -> Count {
        self.rows.values()
            .filter(|row| {
                row.payer == payer
                    && if include_future { row.day != day } else { row.day < day }
                    && row.hold_kind == Some(HoldKind::Purchase)
            })
            .map(|row| Count::from(row.unconfirmed().col())).sum()
    }

    /// The start check: the same decision `reserve` makes, asked without buying. It reads only, and reads the payer's counters for the
    /// day as they are (none yet today is nothing spent), so it never creates the payer-day row `reserve` does.
    pub(crate) fn room_for(
        &self,
        hold: Hold,
        route: &Route,
        now: DateTime<Utc>,
    ) -> Result<Fit, ReserveError> {
        let owner = self.owner_of(route)?;
        // Always at the limit: a start check is strict even from inside a started job.
        self.verdict(
            &owner,
            hold.amount(),
            self.payer_days.get(&(owner.payer, Day::of(now))),
            Day::of(now),
            Weighed::AtTheLimit,
        )
    }

    pub(crate) fn reserve(
        &mut self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        attempt: Uuid,
        now: DateTime<Utc>,
        weighed: Weighed,
    ) -> ReserveResult {
        let owner = self.owner_of(route)?;
        if let Some(row) = self.rows.get(&id) {
            if (hold.kind() == HoldKind::Purchase || row.hold_kind == Some(HoldKind::Purchase))
                && (row.meter != owner.leaf || row.hold_kind != Some(hold.kind())) {
                return Err(ReserveError::Misuse(Misuse::KeyOwnedElsewhere { key: id.uuid() }));
            }
        }
        if let Some(r) = self.existing(id, &owner) {
            return r;
        }
        let led = ReserveError::Ledger;
        let amount = hold.amount();
        let a = Count::from(amount.col());
        let day = Day::of(now);
        // The payer-day row is created by the payer's first reserve of the day, refusals included.
        self.payer_days.entry((owner.payer, day)).or_default();

        match self.verdict(
            &owner,
            amount,
            self.payer_days.get(&(owner.payer, day)),
            day,
            weighed,
        )? {
            Fit::Room => {}
            Fit::Exhausted(e) => return Ok(Reserve::Exhausted(e)),
            Fit::Sealed(reason) => return Ok(Reserve::Sealed(reason)),
        }

        // The insert decides the counters: nothing moves without its row.
        self.rows.insert(
            id,
            Row {
                id,
                payer: owner.payer,
                allowance: owner.allowance,
                meter: owner.leaf,
                day,
                held: amount,
                hold_kind: Some(hold.kind()),
                attempt: Some(attempt),
                charge: None,
                charged: None,
                ended: None,
                listed: None,
                recorded: None,
                created_at: now,
                settled_at: None,
            },
        );
        self.bump(&owner, day, a, a).map_err(led)?;
        Ok(Reserve::Admitted(Admitted {
            ticket: Ticket {
                paid_ref: PaidRef::new(id),
            },
            held: amount,
        }))
    }

    /// Moves the counters of every level the owner has: each meter of the chain, the allowance and
    /// the payer's day. `spent` and `unconfirmed` are deltas.
    fn bump(
        &mut self,
        owner: &Owner,
        day: Day,
        spent: Count,
        unconfirmed: Count,
    ) -> Result<(), LedgerFault> {
        // Compute every level first and write after: a statement that fails in Postgres rolls all
        // of it back, so the fake never leaves half the counters moved.
        let d = self.payer_days.entry((owner.payer, day)).or_default();
        let day_to = (
            grow(d.spent, spent, Table::PayerDay)?,
            grow(d.unconfirmed, unconfirmed, Table::PayerDay)?,
        );
        let mut meters = Vec::new();
        let mut allowance = None;
        if let (Some(leaf), Some(al)) = (owner.leaf, owner.allowance) {
            for m in self.chain_of(leaf)? {
                let row = self.meter(m)?;
                meters.push((
                    m,
                    grow(row.spent, spent, Table::Meter)?,
                    grow(row.unconfirmed, unconfirmed, Table::Meter)?,
                ));
            }
            let row = self.allowance_row(al)?;
            allowance = Some((
                al,
                grow(row.spent, spent, Table::Allowance)?,
                grow(row.unconfirmed, unconfirmed, Table::Allowance)?,
            ));
        }
        let d = self.payer_days.entry((owner.payer, day)).or_default();
        (d.spent, d.unconfirmed) = day_to;
        for (m, s, u) in meters {
            let row = self.meter_mut(m)?;
            (row.spent, row.unconfirmed) = (s, u);
        }
        if let Some((al, s, u)) = allowance {
            let row = self.allowance_mut(al)?;
            (row.spent, row.unconfirmed) = (s, u);
        }
        Ok(())
    }

    fn owner_of_row(row: &Row) -> Owner {
        Owner {
            payer: row.payer,
            leaf: row.meter,
            allowance: row.allowance,
        }
    }

    pub(crate) fn settle(
        &mut self,
        t: &Ticket,
        actual: Actual,
        now: DateTime<Utc>,
    ) -> Result<Settlement, SettleError> {
        let id = t.paid_ref.id();
        let row = self
            .rows
            .get(&id)
            .ok_or(SettleError::UnknownReservation(id))?
            .clone();
        let led = SettleError::Ledger;
        let held = row.held;
        let conflict = |charged: Usd| SettleError::Conflict {
            reservation: id,
            charged,
            attempted: actual,
        };
        match (row.charge, actual) {
            (None, Actual::Unknown { ended }) => {
                let r = self.row_mut(id).map_err(led)?;
                r.charge = Some(StoredCharge::Unknown);
                r.ended = Some(stored_ended(ended));
                r.settled_at = Some(now);
                Ok(Settlement::Closed {
                    held,
                    charged: Charged::Unknown,
                })
            }
            (
                None,
                Actual::Stated {
                    cost,
                    listed,
                    delivery,
                    returned,
                },
            ) => {
                self.close_stated(&row, cost, listed, delivery, returned, now)
                    .map_err(led)?;
                Ok(Settlement::Closed {
                    held,
                    charged: Charged::Amount(cost),
                })
            }
            (Some(StoredCharge::Unknown), Actual::Unknown { .. }) => {
                Ok(Settlement::AlreadyClosed {
                    charged: Charged::Unknown,
                })
            }
            (
                Some(StoredCharge::Unknown),
                Actual::Stated {
                    cost,
                    listed,
                    delivery,
                    returned,
                },
            ) => {
                self.close_stated(&row, cost, listed, delivery, returned, now)
                    .map_err(led)?;
                Ok(Settlement::Corrected {
                    was_unknown_at: held,
                    charged: cost,
                })
            }
            (Some(StoredCharge::Stated | StoredCharge::Unclaimed), Actual::Unknown { .. }) => {
                Ok(Settlement::AlreadyClosed {
                    charged: Charged::Amount(row.charged_or_corrupt().map_err(led)?),
                })
            }
            (
                Some(StoredCharge::Stated | StoredCharge::Unclaimed),
                Actual::Stated { cost, returned, .. },
            ) => {
                let charged = row.charged_or_corrupt().map_err(led)?;
                if cost == charged && row.ended == Some(stored_ended(Ended::Returned(returned))) {
                    Ok(Settlement::AlreadyClosed {
                        charged: Charged::Amount(charged),
                    })
                } else {
                    Err(conflict(charged))
                }
            }
            (Some(StoredCharge::Voided), Actual::Unknown { .. }) => Ok(Settlement::AlreadyClosed {
                charged: Charged::Amount(Usd::ZERO),
            }),
            (Some(StoredCharge::Voided), Actual::Stated { .. }) => Err(conflict(Usd::ZERO)),
            (Some(StoredCharge::Replayed), Actual::Unknown { .. }) => Err(conflict(Usd::ZERO)),
            (Some(StoredCharge::Replayed), Actual::Stated { .. }) => Err(conflict(Usd::ZERO)),
        }
    }

    fn row_mut(&mut self, id: ReservationId) -> Result<&mut Row, LedgerFault> {
        self.rows
            .get_mut(&id)
            .ok_or_else(|| corrupt(Table::Reservation))
    }

    /// A stated close of an open or Unknown row: `spent += m - held`, `unconfirmed -= held`, and an
    /// overrun when the cost is above the hold (the excess is already inside `spent`).
    fn close_stated(
        &mut self,
        row: &Row,
        cost: Usd,
        listed: bool,
        delivery: Delivery,
        returned: Returned,
        now: DateTime<Utc>,
    ) -> Result<(), LedgerFault> {
        let held = Count::from(row.held.col());
        let m = Count::from(cost.col());
        let owner = Self::owner_of_row(row);
        self.bump(&owner, row.day, m - held, -held)?;
        if m > held {
            let excess = m - held;
            let kind = row.hold_kind.ok_or_else(|| corrupt(Table::Reservation))?;
            match owner.leaf {
                // The cap the call went through stops; its ancestors' counters already rose.
                Some(leaf) => {
                    let meter = self.meter_mut(leaf)?;
                    if meter.overrun.is_none() {
                        meter.overrun = Some((now, kind));
                    }
                    meter.overrun_excess = grow(meter.overrun_excess, excess, Table::Meter)?;
                }
                None => {
                    let d = self.payer_days.entry((row.payer, row.day)).or_default();
                    d.ambient_overrun = grow(d.ambient_overrun, excess, Table::PayerDay)?;
                }
            }
        }
        let r = self.row_mut(row.id)?;
        r.charge = Some(match delivery {
            Delivery::Received => StoredCharge::Stated,
            Delivery::Unreceived => StoredCharge::Unclaimed,
        });
        r.charged = Some(cost);
        r.ended = Some(stored_ended(Ended::Returned(returned)));
        r.listed = Some(listed);
        r.settled_at = Some(now);
        Ok(())
    }

    pub(crate) fn void(
        &mut self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        proof: NotSent,
        now: DateTime<Utc>,
    ) -> Result<Voided, LedgerFault> {
        match self.rows.get(&id) {
            None => {
                // Postgres answers `already` for a route with no cap row or no payer: nothing to
                // tombstone against.
                if matches!(route, Route::Cap(m) if !self.meters.contains_key(m)) {
                    return Ok(Voided::AlreadyClosed);
                }
                let owner = match self.owner_of(route) {
                    Ok(o) => o,
                    Err(ReserveError::Misuse(_)) => return Ok(Voided::AlreadyClosed),
                    Err(ReserveError::Ledger(f)) => return Err(f),
                };
                self.rows.insert(
                    id,
                    Row {
                        id,
                        payer: owner.payer,
                        allowance: owner.allowance,
                        meter: owner.leaf,
                        day: Day::of(now),
                        held: hold.amount(),
                        hold_kind: Some(hold.kind()),
                        attempt: Some(proof.attempt()),
                        charge: Some(StoredCharge::Voided),
                        charged: Some(Usd::ZERO),
                        ended: None,
                        listed: None,
                        recorded: None,
                        created_at: now,
                        settled_at: Some(now),
                    },
                );
                Ok(Voided::Tombstoned)
            }
            Some(row) if row.charge.is_some() => Ok(Voided::AlreadyClosed),
            Some(row) if row.attempt != Some(proof.attempt()) => Ok(Voided::NotYours),
            Some(row) => {
                let (held, day, owner) = (row.held, row.day, Self::owner_of_row(row));
                let h = Count::from(held.col());
                self.bump(&owner, day, -h, -h)?;
                let r = self.row_mut(id)?;
                r.charge = Some(StoredCharge::Voided);
                r.charged = Some(Usd::ZERO);
                r.settled_at = Some(now);
                Ok(Voided::Released { held })
            }
        }
    }

    pub(crate) fn open_hold_ids(&self) -> Vec<ReservationId> {
        self.rows
            .values()
            .filter(|r| r.charge.is_none())
            .map(|r| r.id)
            .collect()
    }
}

fn stored_ended(e: Ended) -> StoredEnded {
    match e {
        Ended::Returned(Returned::Ok) => StoredEnded::Ok,
        Ended::Returned(Returned::Err) => StoredEnded::Err,
        Ended::Lost => StoredEnded::Lost,
    }
}
