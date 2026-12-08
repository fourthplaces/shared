//! The attempt: `Allowance::with_work` (a root cap under an allowance) and `Spend::with_cap` (a
//! nested cap) share ONE runner. Open, run the closure inline, wait for the cap's own in-flight
//! calls, seal under the locks, report what was spent (DETAIL, Engine, the `with_cap` body).

use std::fmt;
use std::future::Future;

use crate::errors::{LedgerFault, NestError};
use crate::reads::Sum;
use crate::spend::Spend;
use crate::usd::Usd;

#[cfg(any(feature = "pg", feature = "fakes"))]
mod run;
#[cfg(any(feature = "pg", feature = "fakes"))]
pub use run::{Allowance, CapLedger, Purchase, PurchaseError, Work};

/// What a cap's closure returned, and what the cap spent. `value` is `f`'s return, untouched: if it
/// is a `Result<_, PayError<_>>`, an `OutOfMoney` inside it is still the caller's to match.
#[must_use = "value may hold a PayError::OutOfMoney; read it, and read `cap_spent`"]
pub struct Capped<R> {
    pub value: R,
    /// What THIS cap and the caps nested under it spent. One attempt of the allowance, not the
    /// search's total (other attempts drew from the same allowance): that is
    /// `Reads::spend(Scope::Allowance(key))`.
    pub cap_spent: Spent,
}

impl<R> fmt::Debug for Capped<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Capped")
            .field("cap_spent", &self.cap_spent)
            .finish_non_exhaustive()
    }
}

/// `Sealed`: `Final` (exact) or `Open` (bounded: calls still in flight or unknown at the seal).
/// `Unread`: the seal or its read hit a ledger fault; the outbox keeps sealing, and
/// `Reads::spend(Scope::Cap(key))` gives the same figure later. There is no number in `Unread`
/// and no `Default` for `Spent`: reading it as $0 is a line you write, never a value you get.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Spent {
    Sealed(Sum),
    Unread { fault: LedgerFault },
}

/// Nested caps go this many levels below a root cap (`NestError::TooDeep` past it). The contract's
/// own ruling (budget.contract.md, `NestError`: "at most 3 nested levels"), kept once so the
/// statement, the fake and the schema's `CHECK (depth BETWEEN 0 AND 3)` cannot drift apart: change
/// all three together.
#[cfg(any(feature = "pg", feature = "fakes"))]
pub(crate) const MAX_NEST_DEPTH: u8 = 3;

impl Spend {
    /// A nested cap: every call through `sub` counts against THIS spend's cap and every level
    /// above it AND against `cap`. A sub-cap can never exceed its parent (`ExceedsParent`, never
    /// clamped). Sealed when `f` returns, like the root (the same wait, the same `Sum` under
    /// locks); `spent` is the sub-cap's own family. At most three levels deep.
    pub async fn with_cap<R, Fut>(
        &self,
        cap: Usd,
        f: impl FnOnce(Spend) -> Fut,
    ) -> Result<Capped<R>, NestError>
    where
        Fut: Future<Output = R> + Send,
    {
        self.nested(cap, f).await
    }

    #[cfg(not(any(feature = "pg", feature = "fakes")))]
    async fn nested<R, Fut>(
        &self,
        _cap: Usd,
        _f: impl FnOnce(Spend) -> Fut,
    ) -> Result<Capped<R>, NestError>
    where
        Fut: Future<Output = R> + Send,
    {
        self.absurd()
    }
}
