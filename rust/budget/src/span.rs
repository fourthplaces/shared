//! Every span budget emits, named here and nowhere else (the contract's span table), so a trace's
//! vocabulary is one list the app's telemetry can match exhaustively. The name is an observable
//! contract: a rename breaks every dashboard and alert keyed on it.

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Span {
    #[cfg(feature = "pg")]
    CreatePayer,
    #[cfg(feature = "pg")]
    SetDayCap,
    #[cfg(feature = "pg")]
    OpenAllowance,
    #[cfg(feature = "pg")]
    OpenCap,
    #[cfg(feature = "pg")]
    OpenNested,
    #[cfg(feature = "pg")]
    Reserve,
    #[cfg(feature = "pg")]
    RoomFor,
    #[cfg(feature = "pg")]
    Settle,
    #[cfg(feature = "pg")]
    Void,
    #[cfg(feature = "pg")]
    CostOf,
    #[cfg(feature = "pg")]
    Spend,
    #[cfg(feature = "pg")]
    SpendEach,
    #[cfg(feature = "pg")]
    Admission,
    #[cfg(feature = "pg")]
    Room,
    #[cfg(feature = "pg")]
    Today,
    #[cfg(feature = "pg")]
    Overrun,
    #[cfg(feature = "pg")]
    Audit,
    #[cfg(feature = "pg")]
    StaleOpenMeters,
    #[cfg(feature = "pg")]
    CloseAbandoned,
    #[cfg(feature = "pg")]
    Grant,
    #[cfg(feature = "pg")]
    Seal,
    #[cfg(feature = "pg")]
    SealSwept,
    #[cfg(feature = "pg")]
    RecordReplay,
    #[cfg(feature = "pg")]
    PoolAcquire,
    Pay,
    #[cfg(feature = "pg")]
    OpenWallet,
    #[cfg(feature = "pg")]
    TopUp,
    #[cfg(feature = "pg")]
    Wallet,
    #[cfg(feature = "pg")]
    SetAsideIn,
    #[cfg(feature = "pg")]
    Bill,
    #[cfg(feature = "pg")]
    Activity,
    #[cfg(feature = "pg")]
    DailyTotals,
    #[cfg(all(feature = "pg", feature = "contract-suite"))]
    AuditWallet,
    #[cfg(feature = "pg")]
    Lines,
    #[cfg(feature = "pg")]
    DailyBudgetPeriod,
    #[cfg(feature = "pg")]
    ResetDailyBudget,
}

impl Span {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            #[cfg(feature = "pg")]
            Span::CreatePayer => "budget.create_payer",
            #[cfg(feature = "pg")]
            Span::SetDayCap => "budget.set_day_cap",
            #[cfg(feature = "pg")]
            Span::OpenAllowance => "budget.open_allowance",
            #[cfg(feature = "pg")]
            Span::OpenCap => "budget.open_cap",
            #[cfg(feature = "pg")]
            Span::OpenNested => "budget.open_nested",
            #[cfg(feature = "pg")]
            Span::Reserve => "budget.reserve",
            #[cfg(feature = "pg")]
            Span::RoomFor => "budget.room_for",
            #[cfg(feature = "pg")]
            Span::Settle => "budget.settle",
            #[cfg(feature = "pg")]
            Span::Void => "budget.void",
            #[cfg(feature = "pg")]
            Span::CostOf => "budget.cost_of",
            #[cfg(feature = "pg")]
            Span::Spend => "budget.spend",
            #[cfg(feature = "pg")]
            Span::SpendEach => "budget.spend_each",
            #[cfg(feature = "pg")]
            Span::Admission => "budget.admission",
            #[cfg(feature = "pg")]
            Span::Room => "budget.room",
            #[cfg(feature = "pg")]
            Span::Today => "budget.today",
            #[cfg(feature = "pg")]
            Span::Overrun => "budget.overrun",
            #[cfg(feature = "pg")]
            Span::Audit => "budget.audit",
            #[cfg(feature = "pg")]
            Span::StaleOpenMeters => "budget.stale_open_meters",
            #[cfg(feature = "pg")]
            Span::CloseAbandoned => "budget.close_abandoned",
            #[cfg(feature = "pg")]
            Span::Grant => "budget.grant",
            #[cfg(feature = "pg")]
            Span::Seal => "budget.seal",
            #[cfg(feature = "pg")]
            Span::SealSwept => "budget.seal_swept",
            #[cfg(feature = "pg")]
            Span::RecordReplay => "budget.record_replay",
            #[cfg(feature = "pg")]
            Span::PoolAcquire => "budget.pool_acquire",
            Span::Pay => "budget.pay",
            #[cfg(feature = "pg")]
            Span::OpenWallet => "budget.open_wallet",
            #[cfg(feature = "pg")]
            Span::TopUp => "budget.top_up",
            #[cfg(feature = "pg")]
            Span::Wallet => "budget.wallet",
            #[cfg(feature = "pg")]
            Span::SetAsideIn => "budget.set_aside_in",
            #[cfg(feature = "pg")]
            Span::Bill => "budget.bill",
            #[cfg(feature = "pg")]
            Span::Activity => "budget.activity",
            #[cfg(feature = "pg")]
            Span::DailyTotals => "budget.daily_totals",
            #[cfg(all(feature = "pg", feature = "contract-suite"))]
            Span::AuditWallet => "budget.audit_wallet",
            #[cfg(feature = "pg")]
            Span::Lines => "budget.lines",
            #[cfg(feature = "pg")]
            Span::DailyBudgetPeriod => "budget.daily_budget_period",
            #[cfg(feature = "pg")]
            Span::ResetDailyBudget => "budget.reset_daily_budget",
        }
    }
}
