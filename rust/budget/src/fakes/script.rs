//! Scripted faults, as a decorator over ANY engine. The fake uses it over its own state; the
//! contract suite uses the same decorator over `PgCore`, so one mechanism injects every fault.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::Semaphore;
use uuid::Uuid;

use crate::engine::{
    Actual, Attempt, Engine, Fit, Weighed, NotSent, Reserve, ReserveError, Route, SealedRead,
    SettleError, Settlement, Ticket, Voided,
};
use crate::authority::Authority;
use crate::errors::{AllowanceError, CapError, Exhausted, LedgerFault, NestError, WorkError};
use crate::ids::{AllowanceId, AllowanceKey, MeterId, Payer, ReservationId, WorkKey};
use crate::usd::{Hold, Usd};
use crate::util::{lock, lose_reply};

/// An operation a script can fail, delay or stall. Settle and void failures are `Settle` / `Void`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Op {
    Reserve,
    RoomFor,
    KeepDailyLimitRefusal,
    DailyLimitRefusal,
    Settle,
    Void,
    OpenAllowance,
    OpenCap,
    OpenNested,
    Grant,
    Seal,
    SealSwept,
    CreatePayer,
    SetDayCap,
    CostOf,
    Spend,
    SpendEach,
    Admission,
    Room,
    Today,
    Overrun,
    Audit,
    StaleOpenMeters,
    CloseAbandoned,
    RecordReplay,
    OpenWallet,
    TopUp,
    Wallet,
    Bill,
    Activity,
    DailyTotals,
    AuditWallet,
    Lines,
}

/// A scripted ledger fault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Script {
    /// Fails exactly one call of the op, before it runs.
    FailNext { op: Op, fault: LedgerFault },
    /// Runs the op (it commits), then fails the reply: a lost ack.
    FailAfterCommit { op: Op, fault: LedgerFault },
    /// Runs one call of the op, then holds its reply for `by` (a slow ledger: the row exists).
    Delay { op: Op, by: Duration },
    /// Holds one call of the op before it runs, until `release`.
    StallBefore(Op),
}

/// What the ledger saw, for `FakeLedger::calls`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Call {
    pub op: Op,
    pub id: Option<ReservationId>,
    /// The attempt of a void (its proof) or a reserve.
    pub attempt: Option<Uuid>,
}

pub(crate) enum Gate {
    Run,
    FailBefore(LedgerFault),
    FailAfter(LedgerFault),
    /// Runs the op (it commits), then holds the reply for this long: a slow ledger.
    DelayAfter(Duration),
}

#[derive(Default)]
pub(crate) struct ScriptState {
    scripts: Mutex<Vec<Script>>,
    calls: Mutex<Vec<Call>>,
    stalls: Mutex<Vec<(Op, Arc<Semaphore>)>>,
}

impl ScriptState {
    pub(crate) fn push(&self, s: Script) {
        lock(&self.scripts).push(s);
    }

    pub(crate) fn calls(&self) -> Vec<Call> {
        lock(&self.calls).clone()
    }

    pub(crate) fn record(&self, call: Call) {
        lock(&self.calls).push(call);
    }

    /// For the contract suite, which holds the state but not the `FakeLedger`.
    #[cfg(feature = "contract-suite")]
    pub(crate) fn release_for_suite(&self, op: Op) {
        self.release(op);
    }

    /// How many queued fault scripts have not yet been consumed (contract-suite proof that
    /// injected faults actually fired).
    #[cfg(feature = "contract-suite")]
    pub(crate) fn remaining_scripts(&self) -> usize {
        lock(&self.scripts).len()
    }

    /// How many calls of `op` the scripted engine has observed so far.
    #[cfg(feature = "contract-suite")]
    pub(crate) fn op_count(&self, op: Op) -> usize {
        lock(&self.calls).iter().filter(|c| c.op == op).count()
    }

    pub(crate) fn release(&self, op: Op) {
        let mut stalls = lock(&self.stalls);
        stalls.retain(|(o, sem)| {
            if *o == op {
                sem.add_permits(1 << 20);
                false
            } else {
                true
            }
        });
    }

    /// Each call takes the FIRST script that names its op, so two scripts for one op script two
    /// consecutive calls (a failed attempt and then a stalled retry, for example).
    pub(crate) async fn enter(&self, op: Op) -> Gate {
        let taken = {
            let mut scripts = lock(&self.scripts);
            let at = scripts.iter().position(|s| match s {
                Script::FailNext { op: o, .. }
                | Script::FailAfterCommit { op: o, .. }
                | Script::Delay { op: o, .. } => *o == op,
                Script::StallBefore(o) => *o == op,
            });
            at.map(|i| scripts.remove(i))
        };
        match taken {
            None => Gate::Run,
            Some(Script::FailNext { fault, .. }) => Gate::FailBefore(fault),
            Some(Script::FailAfterCommit { fault, .. }) => Gate::FailAfter(fault),
            Some(Script::Delay { by, .. }) => Gate::DelayAfter(by),
            Some(Script::StallBefore(_)) => {
                let sem = Arc::new(Semaphore::new(0));
                lock(&self.stalls).push((op, sem.clone()));
                drop(sem.acquire().await);
                Gate::Run
            }
        }
    }
}

/// An engine with scripted faults in front of `inner`.
pub(crate) struct ScriptedEngine {
    pub(crate) inner: Arc<dyn Engine>,
    pub(crate) st: Arc<ScriptState>,
}

#[async_trait]
impl Engine for ScriptedEngine {
    async fn reserve(
        &self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        attempt: &Attempt,
        weighed: Weighed,
        authority: Option<&Authority>,
    ) -> Result<Reserve, ReserveError> {
        self.st.record(Call {
            op: Op::Reserve,
            id: Some(id),
            attempt: Some(NotSent::by_attempt(attempt).attempt()),
        });
        match self.st.enter(Op::Reserve).await {
            Gate::Run => self.inner.reserve(id, hold, route, attempt, weighed, authority).await,
            Gate::FailBefore(f) => Err(ReserveError::Ledger(f)),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.reserve(id, hold, route, attempt, weighed, authority).await);
                Err(ReserveError::Ledger(f))
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.reserve(id, hold, route, attempt, weighed, authority).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn room_for(&self, hold: Hold, route: &Route) -> Result<Fit, ReserveError> {
        self.st.record(Call {
            op: Op::RoomFor,
            id: None,
            attempt: None,
        });
        match self.st.enter(Op::RoomFor).await {
            Gate::Run => self.inner.room_for(hold, route).await,
            Gate::FailBefore(f) => Err(ReserveError::Ledger(f)),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.room_for(hold, route).await);
                Err(ReserveError::Ledger(f))
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.room_for(hold, route).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn keep_daily_limit_refusal(
        &self,
        meter: MeterId,
        refused: Exhausted,
    ) -> Result<(), LedgerFault> {
        self.st.record(Call {
            op: Op::KeepDailyLimitRefusal,
            id: None,
            attempt: None,
        });
        match self.st.enter(Op::KeepDailyLimitRefusal).await {
            Gate::Run => self.inner.keep_daily_limit_refusal(meter, refused).await,
            Gate::FailBefore(f) => Err(f),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.keep_daily_limit_refusal(meter, refused).await);
                Err(f)
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.keep_daily_limit_refusal(meter, refused).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn reservation_ids(&self, meter: MeterId) -> Result<Option<Vec<ReservationId>>, LedgerFault> {
        self.inner.reservation_ids(meter).await
    }

    async fn daily_limit_refusal(&self, meter: MeterId) -> Result<Option<Exhausted>, LedgerFault> {
        self.st.record(Call {
            op: Op::DailyLimitRefusal,
            id: None,
            attempt: None,
        });
        match self.st.enter(Op::DailyLimitRefusal).await {
            Gate::Run => self.inner.daily_limit_refusal(meter).await,
            Gate::FailBefore(f) => Err(f),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.daily_limit_refusal(meter).await);
                Err(f)
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.daily_limit_refusal(meter).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn settle(&self, t: &Ticket, actual: Actual) -> Result<Settlement, SettleError> {
        self.st.record(Call {
            op: Op::Settle,
            id: Some(t.paid_ref.id()),
            attempt: None,
        });
        match self.st.enter(Op::Settle).await {
            Gate::Run => self.inner.settle(t, actual).await,
            Gate::FailBefore(f) => Err(SettleError::Ledger(f)),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.settle(t, actual).await);
                Err(SettleError::Ledger(f))
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.settle(t, actual).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn void(
        &self,
        id: ReservationId,
        hold: Hold,
        route: &Route,
        proof: NotSent,
    ) -> Result<Voided, LedgerFault> {
        self.st.record(Call {
            op: Op::Void,
            id: Some(id),
            attempt: Some(proof.attempt()),
        });
        match self.st.enter(Op::Void).await {
            Gate::Run => self.inner.void(id, hold, route, proof).await,
            Gate::FailBefore(f) => Err(f),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.void(id, hold, route, proof).await);
                Err(f)
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.void(id, hold, route, proof).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn open_allowance(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        cap: Usd,
    ) -> Result<AllowanceId, AllowanceError> {
        self.st.record(Call {
            op: Op::OpenAllowance,
            id: None,
            attempt: None,
        });
        match self.st.enter(Op::OpenAllowance).await {
            Gate::Run => self.inner.open_allowance(payer, key, cap).await,
            Gate::FailBefore(f) => Err(AllowanceError::Ledger(f)),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.open_allowance(payer, key, cap).await);
                Err(AllowanceError::Ledger(f))
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.open_allowance(payer, key, cap).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn open_allocation(
        &self,
        payer: Payer,
        key: &AllowanceKey,
        amount: Usd,
    ) -> Result<AllowanceId, AllowanceError> {
        self.st.record(Call {
            op: Op::OpenAllowance,
            id: None,
            attempt: None,
        });
        match self.st.enter(Op::OpenAllowance).await {
            Gate::Run => self.inner.open_allocation(payer, key, amount).await,
            Gate::FailBefore(f) => Err(AllowanceError::Ledger(f)),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.open_allocation(payer, key, amount).await);
                Err(AllowanceError::Ledger(f))
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.open_allocation(payer, key, amount).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn should_wind_down(&self, meter: MeterId) -> Result<bool, LedgerFault> {
        self.inner.should_wind_down(meter).await
    }

    async fn open_cap(&self, allowance: AllowanceId, key: &WorkKey) -> Result<MeterId, CapError> {
        self.st.record(Call {
            op: Op::OpenCap,
            id: None,
            attempt: None,
        });
        match self.st.enter(Op::OpenCap).await {
            Gate::Run => self.inner.open_cap(allowance, key).await,
            Gate::FailBefore(f) => Err(CapError::Ledger(f)),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.open_cap(allowance, key).await);
                Err(CapError::Ledger(f))
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.open_cap(allowance, key).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn open_nested(
        &self,
        parent: MeterId,
        cap: Usd,
        authority: Option<&Authority>,
    ) -> Result<MeterId, NestError> {
        self.st.record(Call {
            op: Op::OpenNested,
            id: None,
            attempt: None,
        });
        match self.st.enter(Op::OpenNested).await {
            Gate::Run => self.inner.open_nested(parent, cap, authority).await,
            Gate::FailBefore(f) => Err(NestError::Ledger(f)),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.open_nested(parent, cap, authority).await);
                Err(NestError::Ledger(f))
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.open_nested(parent, cap, authority).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn open_work(
        &self,
        allowance: AllowanceId,
        key: &WorkKey,
        authority: &Authority,
    ) -> Result<MeterId, WorkError> {
        self.st.record(Call {
            op: Op::OpenCap,
            id: None,
            attempt: None,
        });
        match self.st.enter(Op::OpenCap).await {
            Gate::Run => self.inner.open_work(allowance, key, authority).await,
            Gate::FailBefore(f) => Err(WorkError::Ledger(f)),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.open_work(allowance, key, authority).await);
                Err(WorkError::Ledger(f))
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.open_work(allowance, key, authority).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn open_named_cap(
        &self,
        parent: MeterId,
        key: &WorkKey,
        limit: Usd,
        authority: &Authority,
    ) -> Result<MeterId, WorkError> {
        self.st.record(Call {
            op: Op::OpenNested,
            id: None,
            attempt: None,
        });
        match self.st.enter(Op::OpenNested).await {
            Gate::Run => self.inner.open_named_cap(parent, key, limit, authority).await,
            Gate::FailBefore(f) => Err(WorkError::Ledger(f)),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.open_named_cap(parent, key, limit, authority).await);
                Err(WorkError::Ledger(f))
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.open_named_cap(parent, key, limit, authority).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn close_work(
        &self,
        meter: MeterId,
        authority: &Authority,
    ) -> Result<SealedRead, WorkError> {
        self.st.record(Call {
            op: Op::Seal,
            id: None,
            attempt: None,
        });
        match self.st.enter(Op::Seal).await {
            Gate::Run => self.inner.close_work(meter, authority).await,
            Gate::FailBefore(f) => Err(WorkError::Ledger(f)),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.close_work(meter, authority).await);
                Err(WorkError::Ledger(f))
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.close_work(meter, authority).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }

    async fn seal(&self, meter: MeterId) -> Result<SealedRead, LedgerFault> {
        self.st.record(Call {
            op: Op::Seal,
            id: None,
            attempt: None,
        });
        match self.st.enter(Op::Seal).await {
            Gate::Run => self.inner.seal(meter).await,
            Gate::FailBefore(f) => Err(f),
            Gate::FailAfter(f) => {
                lose_reply(self.inner.seal(meter).await);
                Err(f)
            }
            Gate::DelayAfter(d) => {
                let r = self.inner.seal(meter).await;
                tokio::time::sleep(d).await;
                r
            }
        }
    }
}
