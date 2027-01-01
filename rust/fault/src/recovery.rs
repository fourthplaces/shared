use crate::code::{Blame, Code, Lasts, RetryHint};
use crate::fault::{ChainStop, Fault};

/// Whether repeating an interrupted operation is proven safe against duplicate side effects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReplaySafety {
    /// Target never started, operation is strictly read-only, or effects are idempotently checkpointed.
    Safe,
    /// Side effects may already have occurred; automatic retry or target switch is forbidden.
    NeedsReconciliation,
}

/// Explicit host topology and service policy flags for [`decide_next`].
///
/// Separating universal safety invariants (cancellation, replay safety, provenance gating) from
/// host policy keeps hidden service or topology assumptions out of the recovery function.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryPolicy {
    /// Allow switching to another eligible target when isolation setup fails on the current target
    /// (for example, failing over from a host lacking local isolation to an isolated remote node).
    pub fallback_on_isolation_failure: bool,
    /// Allow switching to another eligible target when the current target rejects the input
    /// (for example, format or schema incompatibility across heterogeneous backends).
    pub fallback_on_input_rejected: bool,
    /// Park terminal unclassified failures (`ProcessFailed`, `ProtocolInvalid`, `Unknown`, etc.)
    /// for an operator (`NeedsOperator`) instead of stopping immediately (`NoEligibleTarget`).
    pub park_unknown_for_operator: bool,
}

impl RecoveryPolicy {
    /// Strict, fail-closed defaults suitable for single-host CLIs, batch jobs, and automated pipelines.
    #[must_use]
    pub const fn fail_closed() -> Self {
        Self {
            fallback_on_isolation_failure: false,
            fallback_on_input_rejected: false,
            park_unknown_for_operator: false,
        }
    }

    /// Fail-closed defaults for operator-monitored services that park terminal unknown failures
    /// for operator inspection.
    #[must_use]
    pub const fn operator_managed() -> Self {
        Self {
            fallback_on_isolation_failure: false,
            fallback_on_input_rejected: false,
            park_unknown_for_operator: true,
        }
    }
}

impl Default for RecoveryPolicy {
    fn default() -> Self {
        Self::fail_closed()
    }
}

/// Host-supplied inputs for a single pure recovery decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryInput {
    pub replay_safety: ReplaySafety,
    pub has_next_eligible_target: bool,
    pub remaining_budget_ms: u32,
    pub default_backoff_ms: u32,
    pub same_target_retries_left: u8,
    pub policy: RecoveryPolicy,
}

/// Pure, deterministic mechanical decision for what a host loop should do after a [`Fault`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextAction {
    /// Retry the same target after `after_ms`. Only emitted when `ReplaySafety::Safe` and `Basis::is_authoritative`.
    RetrySame { after_ms: u32 },
    /// Move to the next eligible target in the fallback chain. Only emitted when `ReplaySafety::Safe`.
    TryNextTarget,
    /// Park the operation and surface operator remediation.
    ParkForOperator { stop: ChainStop },
    /// Terminate without further automatic execution.
    Stop { stop: ChainStop },
}

/// Pure recovery decision function enforcing universal safety invariants first, then honoring
/// explicit [`RecoveryPolicy`] flags:
///
/// 1. [`Code::Cancelled`] always stops immediately.
/// 2. [`ReplaySafety::NeedsReconciliation`] never retries or switches targets automatically.
/// 3. Non-authoritative classifications (`TextHint` / `Unclassified`) never trigger blind
///    same-target retries.
/// 4. Respects `retry_after_ms` against `remaining_budget_ms`.
/// 5. Isolation fallback, input-rejection fallback, and operator parking on unclassified errors
///    are governed explicitly by [`RecoveryPolicy`].
#[must_use]
pub const fn decide_next(fault: Fault, input: RecoveryInput) -> NextAction {
    if matches!(fault.code, Code::Cancelled) {
        return NextAction::Stop {
            stop: ChainStop::Cancelled,
        };
    }

    if matches!(input.replay_safety, ReplaySafety::NeedsReconciliation) {
        return NextAction::ParkForOperator {
            stop: ChainStop::UnsafeToReplay,
        };
    }

    if matches!(fault.code, Code::IsolationFailed) && fault.is_authoritative() {
        if input.policy.fallback_on_isolation_failure && input.has_next_eligible_target {
            return NextAction::TryNextTarget;
        }
        return NextAction::ParkForOperator {
            stop: ChainStop::NeedsOperator,
        };
    }

    if matches!(fault.code, Code::PolicyApprovalRequired) {
        return NextAction::ParkForOperator {
            stop: ChainStop::NeedsOperator,
        };
    }

    let desc = fault.descriptor();

    if matches!(desc.blame, Blame::Input) {
        if input.policy.fallback_on_input_rejected && input.has_next_eligible_target {
            return NextAction::TryNextTarget;
        }
        return NextAction::Stop {
            stop: ChainStop::NoEligibleTarget,
        };
    }

    if fault.is_authoritative()
        && matches!(desc.retry_hint, RetryHint::Backoff)
        && input.same_target_retries_left > 0
    {
        let wait_ms = match fault.retry_after_ms {
            Some(ms) => ms,
            None => input.default_backoff_ms,
        };
        if wait_ms <= input.remaining_budget_ms {
            return NextAction::RetrySame { after_ms: wait_ms };
        }
    }

    if input.has_next_eligible_target {
        return NextAction::TryNextTarget;
    }

    if matches!(fault.code, Code::PaymentRequired) {
        return NextAction::ParkForOperator {
            stop: ChainStop::SpendingLimitReached,
        };
    }

    if matches!(fault.code, Code::PolicyDisclosure) {
        return NextAction::Stop {
            stop: ChainStop::NoEligibleTarget,
        };
    }

    if matches!(desc.lasts, Lasts::UntilFixed) || matches!(desc.blame, Blame::Setup | Blame::Budget)
    {
        return NextAction::ParkForOperator {
            stop: ChainStop::NeedsOperator,
        };
    }

    if matches!(
        fault.code,
        Code::RateLimited | Code::Unavailable | Code::DeadlineExceeded
    ) {
        return NextAction::Stop {
            stop: ChainStop::RetryBudgetExhausted,
        };
    }

    if input.policy.park_unknown_for_operator {
        NextAction::ParkForOperator {
            stop: ChainStop::NeedsOperator,
        }
    } else {
        NextAction::Stop {
            stop: ChainStop::NoEligibleTarget,
        }
    }
}
