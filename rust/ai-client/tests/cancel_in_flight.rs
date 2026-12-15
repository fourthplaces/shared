//! Verifies prompt cancellation across `CallStarts`, pre-dispatch (`$0`), and in-flight requests
//! (drops immediately instead of hanging until give-up, settles `Unknown`, emits `AttemptPaid`,
//! and stops without trying fallback models).
#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ai_client::fakes::{Reply as Say, Script};
use ai_client::{AiClient, CallEvent, Check, Choices, Observer, Prompt, Reason, HAIKU_5_5, LUNA};
use budget::fakes::FakeLedger;
use budget::ledger::{AmbientPayer, CancelCheck, Charge, DayCap, Reads};
use budget::Stopped;
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Serialize, JsonSchema)]
struct Question {
    text: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
struct Reply {
    #[allow(dead_code, reason = "decoded to prove the scripted reply was read")]
    word: String,
}

static TWO_MODELS: Prompt<Question, Reply> =
    Prompt::new("cancel_in_flight", "Say one word.", &[LUNA, HAIKU_5_5], 100);

#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<String>>>);

impl Seen {
    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

impl Observer for Seen {
    fn observe(&self, event: &CallEvent<'_>) {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(format!("{event:?}"));
    }
}

fn question() -> Question {
    Question {
        text: "hello".to_owned(),
    }
}

#[tokio::test]
async fn cancel_before_dispatch_returns_cancelled_with_zero_receipts() {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    let ai = AiClient::scripted(
        Script::new().on(&TWO_MODELS, [Say::answer(serde_json::json!({ "word": "hi" }))]),
        clock,
    );
    let ledger = FakeLedger::open();
    let (spend, cancel) = ledger.paying().cancellable();
    cancel.now();

    let err = ai
        .json(&TWO_MODELS, &question(), &spend)
        .await
        .expect_err("cancelled before dispatch must not succeed");
    assert!(matches!(err.reason, Reason::BudgetStopped(Stopped::Cancelled)));
    assert!(err.receipts.is_empty(), "pre-dispatch cancel must book no paid row");
}

#[tokio::test]
async fn cancel_while_paused_at_call_starts_unblocks_immediately_for_zero() {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    let ai = AiClient::scripted(
        Script::new().on(&TWO_MODELS, [Say::answer(serde_json::json!({ "word": "hi" }))]),
        clock,
    );
    ai.call_starts().pause();

    let ledger = FakeLedger::open();
    let (spend, cancel) = ledger.paying().cancellable();

    let t0 = Instant::now();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(25)).await;
        cancel.now();
    });
    let err = ai
        .json(&TWO_MODELS, &question(), &spend)
        .await
        .expect_err("cancelled while paused must not succeed");
    cancel_task.await.unwrap();

    assert!(
        t0.elapsed() < Duration::from_millis(500),
        "call stayed blocked behind paused CallStarts after cancel: {:?}",
        t0.elapsed()
    );
    assert!(matches!(err.reason, Reason::BudgetStopped(Stopped::Cancelled)));
    assert!(err.receipts.is_empty(), "paused cancel must book no row");
}

#[tokio::test]
async fn cancel_in_flight_aborts_immediately_settles_unknown_and_skips_fallback() {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    let ai = AiClient::scripted(
        Script::new().on(
            &TWO_MODELS,
            [
                // First model hangs for 30s; second model would answer immediately if fallback ran.
                Say::slow(
                    Duration::from_secs(30),
                    Say::answer(serde_json::json!({ "word": "slow" })),
                ),
                Say::answer(serde_json::json!({ "word": "fallback" })),
            ],
        ),
        clock,
    );
    let ledger = FakeLedger::open();
    let (spend, cancel) = ledger.paying().cancellable();
    let seen = Seen::default();

    let t0 = Instant::now();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel.now();
    });
    let err = ai
        .json(&TWO_MODELS, &question(), &spend)
        .observer(seen.clone())
        .await
        .expect_err("in-flight cancel must end unanswered");
    cancel_task.await.unwrap();

    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "in-flight cancel hung instead of aborting immediately: {:?}",
        t0.elapsed()
    );
    assert!(
        matches!(err.reason, Reason::BudgetStopped(Stopped::Cancelled)),
        "expected BudgetStopped(Cancelled), got {:?}",
        err.reason
    );
    assert_eq!(
        err.receipts.len(),
        1,
        "must record the 1 in-flight attempt and never invoke the fallback model"
    );
    let receipt = err.receipts.first().copied().expect("one receipt");
    let costs = ledger.cost_of(&[receipt.id()]).await.unwrap();
    let charge = costs.first().copied().flatten();
    assert!(
        matches!(charge, Some(Charge::Unknown { .. })),
        "in-flight cancel must settle Unknown (never $0), got {charge:?}"
    );
    let events = seen.all();
    assert!(
        events
            .iter()
            .any(|e| e.contains("AttemptPaid") && e.contains(&format!("{receipt:?}"))),
        "observer must receive AttemptPaid for the cancelled in-flight row: {events:?}"
    );
}

#[tokio::test]
async fn panicking_cancel_check_in_flight_preserves_receipt_and_observer_event() {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    let ai = AiClient::scripted(
        Script::new().on(
            &TWO_MODELS,
            [Say::slow(
                Duration::from_secs(30),
                Say::answer(serde_json::json!({ "word": "slow" })),
            )],
        ),
        clock,
    );
    let payer = AmbientPayer::named("panic-check-test");
    let ledger = FakeLedger::open().ambient_payer(payer, DayCap::Unmetered);
    let arm_panic = Arc::new(AtomicBool::new(false));
    let arm_for_check = Arc::clone(&arm_panic);
    let check = CancelCheck::from_fn(move || {
        if arm_for_check.load(Ordering::SeqCst) {
            panic!("synthetic cancel check panic in flight");
        }
        false
    });
    let spend = ledger.ambient(payer, check);
    let seen = Seen::default();

    let t0 = Instant::now();
    let trigger = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        arm_panic.store(true, Ordering::SeqCst);
    });
    let err = ai
        .json(&TWO_MODELS, &question(), &spend)
        .observer(seen.clone())
        .await
        .expect_err("panicking cancel check must fail closed as cancelled");
    trigger.await.unwrap();

    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "panicking cancel check hung instead of failing closed: {:?}",
        t0.elapsed()
    );
    assert!(
        matches!(err.reason, Reason::BudgetStopped(Stopped::Cancelled)),
        "expected BudgetStopped(Cancelled), not AttemptLost; got {:?}",
        err.reason
    );
    assert_eq!(
        err.receipts.len(),
        1,
        "must preserve the booked paid_ref receipt instead of dropping it"
    );
    let receipt = err.receipts.first().copied().expect("one receipt");
    let costs = ledger.cost_of(&[receipt.id()]).await.unwrap();
    let charge = costs.first().copied().flatten();
    assert!(
        matches!(charge, Some(Charge::Unknown { .. })),
        "must settle Unknown, got {charge:?}"
    );
    let events = seen.all();
    assert!(
        events
            .iter()
            .any(|e| e.contains("AttemptPaid") && e.contains(&format!("{receipt:?}"))),
        "observer must still receive AttemptPaid: {events:?}"
    );
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Choices)]
enum Verdict {
    /// Keep the item.
    Keep,
    /// Drop the item.
    Drop,
}

static FALLBACK_PROMPT: Prompt<Question, Verdict> =
    Prompt::new("decide_cancel_fallback", "Choose Keep or Drop.", &[LUNA], 100);

static DECIDE_CHECK: Check<Question, Verdict> =
    Check::jev_first("decide_cancel_check", "Choose Keep or Drop.", &FALLBACK_PROMPT);

#[tokio::test]
async fn cancel_in_flight_decide_aborts_jev_and_skips_fallback_prompt() {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    let ai = AiClient::scripted(
        Script::new()
            .on(
                &DECIDE_CHECK,
                [Say::slow(
                    Duration::from_secs(30),
                    Say::pick(Verdict::Keep, 0.99),
                )],
            )
            .on(
                &FALLBACK_PROMPT,
                [Say::answer(serde_json::json!("Keep"))],
            ),
        clock,
    );
    let ledger = FakeLedger::open();
    let (spend, cancel) = ledger.paying().cancellable();

    let t0 = Instant::now();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(40)).await;
        cancel.now();
    });
    let err = ai
        .decide(&DECIDE_CHECK, &question(), &spend)
        .await
        .expect_err("cancelled decide must not fall back");
    cancel_task.await.unwrap();

    assert!(
        t0.elapsed() < Duration::from_secs(1),
        "decide in-flight cancel hung: {:?}",
        t0.elapsed()
    );
    assert!(matches!(err.reason, Reason::BudgetStopped(Stopped::Cancelled)));
    assert_eq!(
        err.receipts.len(),
        1,
        "must keep Jev's 1 receipt and never invoke the fallback prompt"
    );
}
