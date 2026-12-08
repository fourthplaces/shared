// The policy knobs are std `NonZeroU32`: a zero (or any bare number) does not compile, so
// "zero permits would deadlock every settle" is unrepresentable without a budget-owned newtype per knob.
use budget::ledger::LedgerPolicy;
fn main() {
    let _ = LedgerPolicy {
        settle_concurrency: 0,
        reserve_lock_timeout_ms: 0,
        settle_lock_timeout_ms: 0,
        seal_wait_ms: 0,
        retry_initial_ms: 0,
        retry_max_ms: 0,
        room_overshoot_micro_usd: 0,
    };
}
