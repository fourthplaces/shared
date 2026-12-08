//! The observer sees each receipt when the paying task books it, even when the caller is gone (design.md section 1, fold F1), and it cannot change a
//! call: a panic in it is caught and the paid reply is still handed over. Run on the scripted writer, so the real task, budget and verbs run.

use std::future::{Future, IntoFuture};
use std::sync::{Arc, Mutex, PoisonError};
use std::task::Poll;
use std::time::Duration;

use ai_client::fakes::{Reply as Say, Script};
use ai_client::{AiClient, CallEvent, Observer, Prompt, LUNA};
use budget::fakes::FakeLedger;
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Serialize, JsonSchema)]
struct Question {
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct Reply {
    #[allow(dead_code, reason = "decoded to prove the scripted reply was read")]
    word: String,
}

static ASK: Prompt<Question, Reply> = Prompt::new("observer", "Say one word.", &[LUNA], 100);

/// The events as the words `Debug` writes for them, in order: a test reads what happened, not the types.
#[derive(Clone, Default)]
struct Seen(Arc<Mutex<Vec<String>>>);

impl Seen {
    fn all(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    fn names(&self) -> Vec<String> {
        self.all().iter().map(|line| line.split([' ', '{']).next().unwrap_or("").to_owned()).collect()
    }
}

impl Observer for Seen {
    fn observe(&self, event: &CallEvent<'_>) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(format!("{event:?}"));
    }
}

struct Bomb;

impl Observer for Bomb {
    fn observe(&self, _event: &CallEvent<'_>) {
        panic!("an observer that panics");
    }
}

fn client(steps: Vec<Say>) -> AiClient {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    AiClient::scripted(Script::new().on(&ASK, steps), clock)
}

fn question() -> Question {
    Question { text: "hello".to_owned() }
}

fn answer() -> Say {
    Say::answer(serde_json::json!({ "word": "hello" }))
}

#[tokio::test]
async fn a_call_that_needed_a_repair_ask_shows_one_request_with_two_paid_attempts() {
    let ai = client(vec![Say::Garbled, answer()]);
    let spend = FakeLedger::open().paying();
    let seen = Seen::default();
    let Ok(answered) = ai.json(&ASK, &question(), &spend).observer(seen.clone()).await else { panic!("the scripted call was not answered") };
    assert_eq!(answered.receipts.len(), 2);
    assert_eq!(seen.names(), ["ModelStarted", "AttemptPaid", "AttemptPaid", "ModelAnswered"], "{:?}", seen.all());
    let lines = seen.all();
    for receipt in &answered.receipts {
        assert!(lines.iter().any(|line| line.contains(&format!("{receipt:?}"))), "{receipt:?} is not in the events: {lines:?}");
    }
}

/// The page's refuter F1: drop a `Call` mid-attempt and the observer still gets the `AttemptPaid`, because the task that paid calls it.
#[tokio::test]
async fn a_caller_dropped_mid_call_still_sees_its_row_booked() {
    let ai = client(vec![answer()]);
    let spend = FakeLedger::open().paying();
    let seen = Seen::default();
    let input = question();
    {
        let mut call = Box::pin(ai.json(&ASK, &input, &spend).observer(seen.clone()).into_future());
        let waiting = std::future::poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await;
        assert!(matches!(waiting, Poll::Pending), "the call finished on its first poll, so nothing was handed to a task");
    }
    let mut waited = 0;
    while !seen.names().iter().any(|name| name == "AttemptPaid") {
        assert!(waited < 2_000, "the observer never saw the row of a call whose caller was dropped: {:?}", seen.all());
        waited += 1;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn a_panic_in_the_observer_changes_nothing_the_caller_gets() {
    let ai = client(vec![answer()]);
    let spend = FakeLedger::open().paying();
    let Ok(answered) = ai.json(&ASK, &question(), &spend).observer(Bomb).await else { panic!("a panicking observer turned a paid reply into a failure") };
    assert_eq!(answered.receipts.len(), 1);
}
