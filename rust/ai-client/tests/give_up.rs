//! A prompt can state its own give-up (`Prompt::give_up_after`), for an input long enough to sit in the tail of the model's measurement.
//!
//! The scripted writer sleeps on the runtime's PAUSED clock, so the real attempt, the real timeout and the real budget run and the test
//! takes no time. Haiku 5.5's own bound is 10 s (`models.rs`); the scripted reply takes 12 s.

use std::time::Duration;

use ai_client::fakes::{Reply as Say, Script};
use ai_client::{AiClient, GiveUp, Prompt, Reason, HAIKU_5_5};
use budget::fakes::FakeLedger;
use budget::Spend;
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Serialize, JsonSchema)]
struct Question {
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct Reply {
    word: String,
}

static USUAL: Prompt<Question, Reply> = Prompt::new("give-up", "Say one word.", &[HAIKU_5_5], 100);
static PATIENT: Prompt<Question, Reply> = Prompt::new("give-up", "Say one word.", &[HAIKU_5_5], 100).give_up_after(GiveUp::measured(60, "test: a reply that takes 12 s"));

fn client(script: Script) -> (AiClient, Spend) {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    (AiClient::scripted(script, clock), FakeLedger::open().paying())
}

fn slow() -> Say {
    Say::slow(Duration::from_secs(12), Say::answer(serde_json::json!({ "word": "hello" })))
}

fn question() -> Question {
    Question { text: "hello".to_owned() }
}

#[tokio::test(start_paused = true)]
async fn a_reply_slower_than_the_models_bound_is_cut_and_still_paid_for() {
    let (ai, spend) = client(Script::new().on(&USUAL, [slow()]));
    let Err(unanswered) = ai.json(&USUAL, &question(), &spend).await else { panic!("a 12 s reply was read under a 10 s bound") };
    assert!(matches!(unanswered.reason, Reason::RetryAfter), "{:?}", unanswered.reason);
    assert_eq!(unanswered.receipts.len(), 1, "the cut call was billed, so its receipt is the caller's proof");
}

#[tokio::test(start_paused = true)]
async fn the_same_reply_is_read_under_the_prompts_own_bound() {
    let (ai, spend) = client(Script::new().on(&USUAL, [slow()]));
    let Ok(answered) = ai.json(&PATIENT, &question(), &spend).await else { panic!("a 12 s reply was cut under a 60 s bound") };
    assert_eq!(answered.answer.word, "hello");
}

#[test]
fn the_longest_call_follows_the_prompts_bound_and_the_digest_does_not() {
    assert_eq!(USUAL.longest_call(), Duration::from_secs(20), "twice the model's 10 s");
    assert_eq!(PATIENT.longest_call(), Duration::from_secs(120), "twice the prompt's 60 s");
    assert_eq!(USUAL.digest(), PATIENT.digest(), "a bound is not what a prompt is: changing it must not move the digest a stored answer is keyed by");
}

// The repair ask is a second paid call with its own bound. If it fell back to the model's bound, a prompt that states a longer give-up
// would be read on its first ask and cut on its repair, and the caller would get `Unreadable` for a reply the prompt had said to wait for.
fn wrong_shape_then_slow() -> Vec<Say> {
    vec![Say::answer(serde_json::json!({ "wrong": 1 })), slow()]
}

#[tokio::test(start_paused = true)]
async fn the_repair_ask_is_read_under_the_prompts_own_bound() {
    let (ai, spend) = client(Script::new().on(&USUAL, wrong_shape_then_slow()));
    match ai.json(&PATIENT, &question(), &spend).await {
        Ok(answered) => assert_eq!(answered.answer.word, "hello"),
        Err(unanswered) => panic!("a 12 s repair reply was cut under a 60 s bound: {:?}, {} receipts", unanswered.reason, unanswered.receipts.len()),
    }
}

#[tokio::test(start_paused = true)]
async fn the_repair_ask_is_cut_under_the_models_bound_when_the_prompt_states_none() {
    let (ai, spend) = client(Script::new().on(&USUAL, wrong_shape_then_slow()));
    let Err(unanswered) = ai.json(&USUAL, &question(), &spend).await else { panic!("a 12 s repair reply was read under a 10 s bound") };
    assert!(matches!(unanswered.reason, Reason::Unreadable | Reason::RetryAfter), "{:?}", unanswered.reason);
    assert_eq!(unanswered.receipts.len(), 2, "both the first ask and the cut repair were billed");
}
