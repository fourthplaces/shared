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

/// Host-supplied inputs for a single pure recovery decision.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveryInput {
    pub replay_safety: ReplaySafety,
    pub has_next_eligible_target: bool,
    pub remaining_budget_ms: u32,
    pub default_backoff_ms: u32,
    pub same_target_retries_left: u8,
}

/// Pure, deterministic mechanical decision for what a host loop should do after a [`Fault`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextAction {
    /// Retry the same target after `after_ms`. Only emitted when `ReplaySafety::Safe` and `Basis::is_authoritative`.
    RetrySame { after_ms: u32 },
    /// Move to the next eligible target in the fallback chain. Only emitted when `ReplaySafety::Safe`.
    TryNextTarget,
    /// Park the request and surface operator remediation.
    ParkForOperator { stop: ChainStop },
    /// Terminate without further automatic execution.
    Stop { stop: ChainStop },
}

/// Pure recovery decision function enforcing universal safety invariants:
///
/// 1. [`Code::Cancelled`] always stops immediately.
/// 2. [`Code::IsolationFailed`] never retries or falls back outside the required boundary.
/// 3. [`ReplaySafety::NeedsReconciliation`] never retries or switches targets automatically.
/// 4. Non-authoritative classifications (`TextHint` / `Unclassified`) never trigger blind
///    same-target retries.
/// 5. Respects `retry_after_ms` against `remaining_budget_ms`.
#[must_use]
pub const fn decide_next(fault: Fault, input: RecoveryInput) -> NextAction {
    if matches!(fault.code, Code::Cancelled) {
        return NextAction::Stop {
            stop: ChainStop::Cancelled,
        };
    }

    if matches!(fault.code, Code::IsolationFailed) && fault.is_authoritative() {
        return NextAction::ParkForOperator {
            stop: ChainStop::NeedsOperator,
        };
    }

    if matches!(input.replay_safety, ReplaySafety::NeedsReconciliation) {
        return NextAction::ParkForOperator {
            stop: ChainStop::UnsafeToReplay,
        };
    }

    let desc = fault.descriptor();

    if matches!(desc.blame, Blame::Input) {
        return NextAction::Stop {
            stop: ChainStop::NoEligibleTarget,
        };
    }

    if matches!(fault.code, Code::PolicyApprovalRequired) {
        return NextAction::ParkForOperator {
            stop: ChainStop::NeedsOperator,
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

    if matches!(desc.lasts, Lasts::UntilFixed) || matches!(desc.blame, Blame::Setup | Blame::Budget)
    {
        return NextAction::ParkForOperator {
            stop: ChainStop::NeedsOperator,
        };
    }

    if matches!(fault.code, Code::RateLimited | Code::Unavailable | Code::DeadlineExceeded) {
        return NextAction::Stop {
            stop: ChainStop::BudgetExhausted,
        };
    }

    NextAction::ParkForOperator {
        stop: ChainStop::NeedsOperator,
    }
}
