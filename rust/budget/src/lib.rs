//! budget: reserve and settle money against a payer's day cap, an allowance and nested caps, and
//! say for every sum exactly what was spent and what is unknown.
//!
//! Four import paths (contract section 2):
//! - the crate root: what a paid-call organ imports, and only that;
//! - [`ledger`]: the APP only;
//! - `pg` (feature `pg`): the app only, the one place sqlx is named;
//! - `fakes` (feature `fakes`): dev-dependency only.
//!
//! With neither feature this is the ORGAN build: the root types and the five `Spend` signatures a
//! paid-call organ compiles against, no sqlx, and no engine, so no `Spend` can be made in it (the
//! app's build has `pg`, and feature unification gives the organ the real one). The engine-driven
//! code (`engine`, `hub`, `config`, `spend::run`, `cap::run`) is compiled only with `pg` or
//! `fakes`.
// Doctest-only so the README's examples are compiled and run, while rendered docs keep the text above.
#![cfg_attr(doctest, doc = include_str!("../README.md"))]

#[macro_use]
mod codes;
#[cfg(any(feature = "pg", feature = "fakes"))]
mod authority;
mod cap;
#[cfg(any(feature = "pg", feature = "fakes"))]
mod config;
mod cost;
#[cfg(any(feature = "pg", feature = "fakes"))]
mod engine;
mod errors;
#[cfg(any(feature = "pg", feature = "fakes"))]
mod hub;
mod ids;
mod reads;
mod span;
mod spend;
mod usd;
mod util;
mod wallet;

#[cfg(feature = "contract-suite")]
pub mod contract;
#[cfg(feature = "fakes")]
pub mod fakes;
#[cfg(feature = "pg")]
pub mod pg;

pub use cap::{Capped, Spent};
pub use cost::{
    Billed, CallCost, MeteredFailure, MeteredReply, Effect, ErrCost, FailCost, Metered, MeteredErr,
    NotActedOn, Once, Prior, Repeatable, ReplyKind, Skipped, Undecided,
};
pub use errors::{
    AuthorityFailed, Exhausted, LedgerFault, Limit, Misuse, NestError, PayError, Sqlstate,
    StartFailed, Stopped,
};
pub use ids::{BadValue, Day, PaidRef, ReservationId, SealReason};
pub use reads::{Ceiling, Floor, Sum};
pub use spend::{Cancel, Spend};
pub use usd::{Hold, HoldError, MissFactor, Price, Split, Usd, UsdError};

/// The APP's import path: setup, lifecycle, sweeps and reads.
pub mod ledger {
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub use crate::authority::Authority;
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub use crate::cap::{Allowance, CapLedger, Purchase, PurchaseError, Work};
    #[cfg(any(feature = "pg", feature = "fakes"))]
    pub use crate::config::{CancelCheck, Clock, LedgerPolicy, Pending, Setup};
    pub use crate::errors::{
        AllowanceError, CapConflict, CapError, LifecycleError, OpenError, ReadError, ReplayError,
        SetupError, WalletError, WorkError,
    };
    pub use crate::ids::{
        AllowanceId, AllowanceKey, AmbientPayer, AnyPayer, Cap, Day, DayCap, IdemKey, LineId,
        MeterState, Noun, Payer, Reference, ReplayId, UnitId, WorkKey,
    };
    pub use crate::reads::{
        Abandon, AbandonedSweep, Admin, Admission, Applied, Buckets, Charge, CounterKind, Cursor,
        DayReads, Drift, Granted, OverrunRecord, Page, Parts, Reads, Remaining, ReplayLedger,
        ReplayTo, Room, Scope, Stale, StaleMeters, Sweeps, Today,
    };
    pub use crate::usd::HoldKind;
    pub use crate::wallet::{
        SetAside, Balance, Bill, BudgetReset, CreditTransfer, DailyTotal, Activity, BillOptions, Billing, Line,
        LineState, ActivityPage, ActivityOptions, ActivityCursor, ToppedUp, TopUp, TopUpKind,
        TransferDirection, TransferReceipt, TransferRefusal,
        WalletCoverage, WalletCounter, WalletDrift, WalletNow, WalletState, Wallets,
    };
    // The app's telemetry matches every span name budget emits (a rename breaks dashboards).
    pub use crate::span::Span;
}
