//! App-supplied machinery: the injected clock, the cancel check, and every knob. Nothing here
//! reads the environment.

use std::fmt;
use std::num::NonZeroU32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use chrono::{DateTime, Utc};

use crate::ids::{AnyPayer, DayCap};

/// Polled ONCE per call, after admission and before `call` is invoked. true: the hold is voided,
/// `Stopped::Cancelled`, $0. Also observable while a call is in flight via [`crate::Spend::cancelled`].
#[derive(Clone)]
pub struct CancelCheck {
    check: Arc<dyn Fn() -> bool + Send + Sync>,
    wait: CancelWait,
}

#[derive(Clone)]
enum CancelWait {
    Never,
    Custom,
    Flagged {
        notify: Arc<tokio::sync::Notify>,
        parent: Option<Arc<CancelWait>>,
    },
}

impl CancelWait {
    fn collect(&self, notifies: &mut Vec<Arc<tokio::sync::Notify>>, has_custom: &mut bool) {
        match self {
            CancelWait::Never => {}
            CancelWait::Custom => *has_custom = true,
            CancelWait::Flagged { notify, parent } => {
                notifies.push(Arc::clone(notify));
                if let Some(parent) = parent {
                    parent.collect(notifies, has_custom);
                }
            }
        }
    }
}

impl CancelCheck {
    pub fn never() -> Self {
        CancelCheck {
            check: Arc::new(|| false),
            wait: CancelWait::Never,
        }
    }

    pub fn from_fn(f: impl Fn() -> bool + Send + Sync + 'static) -> Self {
        CancelCheck {
            check: Arc::new(f),
            wait: CancelWait::Custom,
        }
    }

    pub(crate) fn cancelled(&self) -> bool {
        (self.check)()
    }

    /// Evaluates `self.cancelled()` without unwinding: a panicking custom `CancelCheck` fails
    /// closed (returns `true`) and logs, so in-flight observers never kill a paying task and
    /// drop its `PaidRef` receipt.
    fn cancelled_or_panicked(&self) -> bool {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.cancelled())) {
            Ok(flag) => flag,
            Err(_) => {
                tracing::error!("a CancelCheck panicked while observing cancellation; treating as cancelled");
                true
            }
        }
    }

    /// The one rule by which a child scope (a nested cap, a switched Spend) is stopped: by its own
    /// flag, and by whatever stops its parent. Written once so the two children cannot disagree
    /// about whether a parent's cancel reaches them.
    pub(crate) fn flagged(
        flag: Arc<AtomicBool>,
        notify: Arc<tokio::sync::Notify>,
        parent: Option<CancelCheck>,
    ) -> CancelCheck {
        match parent {
            None => CancelCheck {
                check: Arc::new(move || flag.load(Ordering::SeqCst)),
                wait: CancelWait::Flagged {
                    notify,
                    parent: None,
                },
            },
            Some(parent) => {
                let parent_wait = Arc::new(parent.wait.clone());
                CancelCheck {
                    check: Arc::new(move || flag.load(Ordering::SeqCst) || parent.cancelled()),
                    wait: CancelWait::Flagged {
                        notify,
                        parent: Some(parent_wait),
                    },
                }
            }
        }
    }

    /// Resolves once `self.cancelled()` becomes true (or panics, failing closed). Instant
    /// (Notify-backed, zero polling) for `Cancel::now()` and `with_work`/`with_cap` drop chains;
    /// falls back to 25 ms polling only when a custom `CancelCheck::from_fn` sits at the root.
    pub(crate) async fn wait_cancelled(&self) {
        if self.cancelled_or_panicked() {
            return;
        }
        let mut notifies = Vec::new();
        let mut has_custom = false;
        self.wait.collect(&mut notifies, &mut has_custom);
        if notifies.is_empty() && !has_custom {
            std::future::pending::<()>().await;
            return;
        }
        loop {
            let mut futs: Vec<_> = notifies.iter().map(|n| Box::pin(n.notified())).collect();
            for fut in &mut futs {
                fut.as_mut().enable();
            }
            if self.cancelled_or_panicked() {
                return;
            }
            let any_notify = async {
                if futs.is_empty() {
                    std::future::pending::<()>().await;
                } else {
                    let (_out, _idx, _rest) = futures_util::future::select_all(futs).await;
                }
            };
            if has_custom {
                match tokio::time::timeout(Duration::from_millis(25), any_notify).await {
                    Ok(()) | Err(_) => {}
                }
            } else {
                any_notify.await;
            }
        }
    }
}

impl fmt::Debug for CancelCheck {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CancelCheck(..)")
    }
}

/// The injected time: the app owns ONE world clock and hands it in (`Clock::from_fn(move ||
/// world.now())`). Budget never reads the wall clock itself: its leaves take `now` as a value, so
/// a mock world drives every stamp, the UTC day and every elapsed-time figure from one handle.
#[derive(Clone)]
pub struct Clock(Arc<dyn Fn() -> DateTime<Utc> + Send + Sync>);

impl Clock {
    /// `f` must not panic.
    pub fn from_fn(f: impl Fn() -> DateTime<Utc> + Send + Sync + 'static) -> Clock {
        Clock(Arc::new(f))
    }

    pub(crate) fn now(&self) -> DateTime<Utc> {
        (self.0)()
    }
}

impl fmt::Debug for Clock {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Clock(..)")
    }
}

/// A failed settle, void or seal is re-submitted, doubling from `initial` to `max`
/// milliseconds, no jitter, no attempt cap, until the ledger answers. A fault that `is_bug()` is
/// not re-submitted: it ends the item and the app's sweep closes the row. Built from a validated
/// `LedgerPolicy` (zero is unrepresentable, `initial <= max` is checked at `open`), or from the
/// fake's own constants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct Backoff {
    initial_ms: u32,
    max_ms: u32,
}

impl Backoff {
    #[cfg(feature = "fakes")]
    pub(crate) const fn from_millis(initial: u32, max: u32) -> Backoff {
        assert!(initial > 0, "Backoff: initial must be above zero");
        assert!(initial <= max, "Backoff: initial must not exceed max");
        Backoff {
            initial_ms: initial,
            max_ms: max,
        }
    }

    #[cfg(feature = "pg")]
    pub(crate) fn of(policy: &LedgerPolicy) -> Backoff {
        Backoff {
            initial_ms: policy.retry_initial_ms.get(),
            max_ms: policy.retry_max_ms.get(),
        }
    }

    /// The wait before attempt number `attempt` (0 is the first retry).
    pub(crate) fn delay(&self, attempt: u32) -> Duration {
        let ms = (self.initial_ms as u64)
            .saturating_mul(1u64 << attempt.min(32))
            .min(self.max_ms as u64);
        Duration::from_millis(ms)
    }
}

/// Every knob passed in, none read from env; the app commits each number with its measured source
/// (`LedgerPolicy::default()` is the one set every program in this tree committed to; a program
/// that measured a different number overrides that field). ONE validated struct of std
/// `NonZeroU32`: zero is unrepresentable by std,
/// and the one relation between two fields (`retry_initial_ms <= retry_max_ms`) is checked by
/// `PgLedger::open` (`OpenError::RetryBackwards`). A new knob is a new field here, not a new type.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LedgerPolicy {
    /// Settles and voids in flight at once; below the pool's max_connections so they cannot
    /// starve reserves.
    pub settle_concurrency: NonZeroU32,
    /// Applied INSIDE the reserve function: one place owns the bound.
    pub reserve_lock_timeout_ms: NonZeroU32,
    /// How long a settle or void waits for a counter lock before it fails `Busy`; the outbox
    /// then re-submits it, so a settle is delayed, never dropped. (No statement timeout is set: an
    /// executing settle is never cut.)
    pub settle_lock_timeout_ms: NonZeroU32,
    /// How long a cap's end waits for its OWN in-flight calls before sealing (expiry is not an
    /// error); the app's longest-call p99.
    pub seal_wait_ms: NonZeroU32,
    /// The outbox's retry knob (and the inline fallback's): the first wait, doubling to
    /// `retry_max_ms`.
    pub retry_initial_ms: NonZeroU32,
    pub retry_max_ms: NonZeroU32,
    /// The most a call inside `Spend::with_room` may pass the allowance's cap by. One number for the app,
    /// in millionths of a dollar. Payer days and nested caps stay hard even inside a started job.
    /// Actual charges above a hold are recorded in full; this is an admission bound, not a provider price guarantee.
    pub room_overshoot_micro_usd: NonZeroU32,
}

/// The values the shelved first core's runner opened its ledger with, for a program that has measured none of its own; one that measured another overrides that field
/// (`..LedgerPolicy::default()`). Written once so programs cannot drift apart on money. It is checked at open like any other policy, so a pool too small for
/// `settle_concurrency` is refused (`OpenError::SettleNotBelowPool`), never silently run.
impl Default for LedgerPolicy {
    fn default() -> LedgerPolicy {
        // A const, so a zero here is a build error and not a panic on the day a program opens its ledger.
        const POLICY: LedgerPolicy = LedgerPolicy {
            settle_concurrency: knob(4),
            reserve_lock_timeout_ms: knob(2_000),
            settle_lock_timeout_ms: knob(5_000),
            seal_wait_ms: knob(30_000),
            retry_initial_ms: knob(200),
            retry_max_ms: knob(5_000),
            // The most a started job may pass a limit by: one number for the whole app, $1. Founder 2026-10-19, "Sure, go ahead with the
            // recommendations." (to: "add ONE app-wide number, the most any started job may go past its limits (proposed $1)").
            room_overshoot_micro_usd: knob(1_000_000),
        };
        POLICY
    }
}

const fn knob(n: u32) -> NonZeroU32 {
    match NonZeroU32::new(n) {
        Some(n) => n,
        None => panic!("a policy knob is never zero"),
    }
}

/// What is open at the deadline of `flush`; those rows are swept Unknown if the process exits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, thiserror::Error)]
#[error("{settles} settles, {voids} voids, {seals} seals, {in_flight} calls still open")]
pub struct Pending {
    pub settles: u32,
    pub voids: u32,
    pub seals: u32,
    pub in_flight: u32,
}

#[derive(Debug, Clone)]
pub struct Setup<'a> {
    pub policy: LedgerPolicy,
    pub clock: Clock,
    /// The payers declared at `open`: the `AnyPayer` says which kind.
    pub payers: &'a [(AnyPayer, DayCap)],
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_doubles_and_clamps() {
        let b = Backoff {
            initial_ms: 200,
            max_ms: 5_000,
        };
        assert_eq!(b.delay(0), Duration::from_millis(200));
        assert_eq!(b.delay(1), Duration::from_millis(400));
        assert_eq!(b.delay(10), Duration::from_millis(5_000));
        assert_eq!(b.delay(1000), Duration::from_millis(5_000));
    }
}
