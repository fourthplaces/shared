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

    /// Fixed descriptor and policy tuple for this fault's [`Code`].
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

/// How an individual candidate target in a fallback chain ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AttemptOutcome {
    /// Target was skipped before launch (for example, an open circuit breaker or disclosure fence).
    Skipped { fault: Fault },
    /// Target was attempted and failed.
    Failed {
        fault: Fault,
        exit_code: Option<i32>,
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
    pub const fn exit_code(&self) -> Option<i32> {
        match self {
            Self::Skipped { .. } => None,
            Self::Failed { exit_code, .. } => *exit_code,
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
    NoEligibleTarget,
    BudgetExhausted,
    NeedsOperator,
    UnsafeToReplay,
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

    /// Deterministically select the highest-actionability fault across recorded attempts, preferring
    /// actual `Failed` attempts over pre-launch `Skipped` entries and authoritative classifications
    /// (`Runtime` / `StructuredProtocol`) over advisory hints.
    #[must_use]
    pub fn primary_fault(&self) -> Fault {
        self.attempts
            .iter()
            .max_by_key(|a| {
                let f = a.outcome.fault();
                let was_attempted = !matches!(a.outcome, AttemptOutcome::Skipped { .. });
                (was_attempted, f.is_authoritative(), f.descriptor().actionability)
            })
            .map(|a| a.outcome.fault())
            .unwrap_or_else(|| match self.stop {
                ChainStop::Cancelled => Fault::new(Code::Cancelled, Basis::Runtime),
                ChainStop::NoEligibleTarget => Fault::new(Code::PolicyDisclosure, Basis::Unclassified),
                ChainStop::BudgetExhausted => Fault::new(Code::PaymentRequired, Basis::Unclassified),
                ChainStop::NeedsOperator | ChainStop::UnsafeToReplay => {
                    Fault::new(Code::Unknown, Basis::Unclassified)
                }
            })
    }
}
