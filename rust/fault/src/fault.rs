use serde::{Deserialize, Serialize};

use crate::capture::EvidenceRef;
use crate::code::{Basis, Code, Descriptor};
use crate::view::ComponentLabel;

/// Compact, `Copy`, string-free operational fault.
///
/// Intentionally does **not** implement `std::fmt::Display`: callers cannot accidentally render a
/// `Fault` into a user-facing surface via `format!("{fault}")` or `to_string()`. Project through
/// [`crate::project_member`] or [`crate::project_operator`] instead.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fault {
    pub code: Code,
    pub basis: Basis,
    pub retry_after_ms: Option<u32>,
}

impl Fault {
    #[must_use]
    pub const fn new(code: Code, basis: Basis) -> Self {
        Self {
            code,
            basis,
            retry_after_ms: None,
        }
    }

    #[must_use]
    pub const fn with_retry_after_ms(mut self, retry_after_ms: u32) -> Self {
        self.retry_after_ms = Some(retry_after_ms);
        self
    }

    /// Fixed descriptor tuple for this fault's [`Code`].
    #[must_use]
    pub const fn descriptor(self) -> Descriptor {
        self.code.descriptor()
    }

    /// True iff this fault's provenance is authoritative enough for automated decisions.
    #[must_use]
    pub const fn is_authoritative(self) -> bool {
        self.basis.is_authoritative()
    }
}

/// Optional transport-level numeric status code recorded alongside a failed attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub enum StatusDetail {
    /// Child process exit status code (e.g. `1`, `127`).
    ExitCode(i32),
    /// HTTP response status code (e.g. `401`, `429`, `502`).
    HttpStatus(u16),
    /// Operating-system error number (`errno` / `raw_os_error`).
    OsError(i32),
}

/// How an individual candidate target in a fallback chain ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// Target was skipped before execution (for example, an open circuit breaker or disclosure fence).
    Skipped { fault: Fault },
    /// Target was attempted and failed.
    Failed {
        fault: Fault,
        status: Option<StatusDetail>,
        evidence: Option<EvidenceRef>,
    },
}

impl AttemptOutcome {
    #[must_use]
    pub const fn fault(&self) -> Fault {
        match self {
            Self::Skipped { fault } | Self::Failed { fault, .. } => *fault,
        }
    }

    #[must_use]
    pub const fn status(&self) -> Option<StatusDetail> {
        match self {
            Self::Skipped { .. } => None,
            Self::Failed { status, .. } => *status,
        }
    }

    #[must_use]
    pub fn evidence(&self) -> Option<&EvidenceRef> {
        match self {
            Self::Skipped { .. } => None,
            Self::Failed { evidence, .. } => evidence.as_ref(),
        }
    }
}

/// One candidate attempt recorded during a fallback chain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptRecord {
    pub component: ComponentLabel,
    pub outcome: AttemptOutcome,
}

/// Terminal stop reason for an exhausted fallback chain.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChainStop {
    /// No candidate target satisfied eligibility constraints (policy, capability, or breaker state).
    NoEligibleTarget,
    /// Retry count or time budget was exhausted before any target succeeded.
    RetryBudgetExhausted,
    /// Account balance or monetary spending limit prevented further attempts.
    SpendingLimitReached,
    /// Automated recovery stopped; operator intervention is required.
    NeedsOperator,
    /// Side effects may have occurred; automatic replay is forbidden.
    UnsafeToReplay,
    /// Caller or host cancelled the operation.
    Cancelled,
}

/// Complete typed failure record for an operation across zero or more candidate attempts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunFailure {
    pub attempts: Vec<AttemptRecord>,
    pub stop: ChainStop,
}

impl RunFailure {
    #[must_use]
    pub fn new(attempts: Vec<AttemptRecord>, stop: ChainStop) -> Self {
        Self { attempts, stop }
    }

    /// Deterministically select the primary fault across recorded attempts, preferring actual
    /// `Failed` attempts over pre-launch `Skipped` entries, authoritative provenance over advisory
    /// hints, and higher intrinsic [`crate::Descriptor::specificity`] over generic codes.
    #[must_use]
    pub fn primary_fault(&self) -> Fault {
        self.primary_fault_by(|a| {
            let f = a.outcome.fault();
            let was_attempted = !matches!(a.outcome, AttemptOutcome::Skipped { .. });
            (was_attempted, f.is_authoritative(), f.descriptor().specificity)
        })
    }

    /// Select the primary fault using a caller-defined ranking key (highest key wins).
    ///
    /// When `attempts` is empty, falls back strictly to facts directly implied by [`Self::stop`]
    /// without fabricating a specific policy or dependency fault.
    #[must_use]
    pub fn primary_fault_by<K: Ord>(&self, mut rank: impl FnMut(&AttemptRecord) -> K) -> Fault {
        self.attempts
            .iter()
            .max_by_key(|a| rank(a))
            .map(|a| a.outcome.fault())
            .unwrap_or_else(|| match self.stop {
                ChainStop::Cancelled => Fault::new(Code::Cancelled, Basis::Runtime),
                ChainStop::SpendingLimitReached => {
                    Fault::new(Code::PaymentRequired, Basis::Unclassified)
                }
                ChainStop::NoEligibleTarget
                | ChainStop::RetryBudgetExhausted
                | ChainStop::NeedsOperator
                | ChainStop::UnsafeToReplay => Fault::new(Code::Unknown, Basis::Unclassified),
            })
    }
}
