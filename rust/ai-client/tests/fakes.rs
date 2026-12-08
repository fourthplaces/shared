//! The scripted client and the keys it stands in for: scripted by job const and by input, recorded, refused when a script is written wrong, and the endings it makes with real
//! receipts. Also the things an owner of a const reads off its job: what a transcription holds, what room an input leaves, the key a decide row is stored under.

#![allow(clippy::indexing_slicing, reason = "tests assert by panicking")]

use std::time::Duration;

use ai_client::fakes::{answered, ended, Reply, Script};
use ai_client::{AiClient, Check, Choices, Keys, Prompt, Reason, Transcriber, HAIKU_5_5, LUNA, TEXT_EMBEDDING_3_SMALL, UNIVERSAL_2, UNIVERSAL_3_5_PRO};
use budget::fakes::FakeLedger;
use budget::Usd;
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Serialize, JsonSchema)]
struct Question {
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct Word {
    word: String,
}

static ASK: Prompt<Question, Word> = Prompt::new("fakes-ask", "Say one word.", &[LUNA], 100);

fn question(text: &str) -> Question {
    Question { text: text.to_owned() }
}

fn clock() -> Clock {
    Clock::manual(Time::UNIX_EPOCH).0
}

fn by_text(input: &Value) -> Reply {
    Reply::answer(json!({ "word": input["text"].as_str().unwrap_or("?").to_uppercase() }))
}

#[tokio::test]
async fn a_job_asked_in_parallel_is_answered_by_its_input_and_not_by_the_order_callers_arrive_in() {
    let (script, recorded) = Script::new().on_input(&ASK, by_text).recording();
    let ai = AiClient::scripted(script, clock());
    let spend = FakeLedger::open().paying();
    let (first, second) = (question("one"), question("two"));
    let (a, b) = tokio::join!(ai.json(&ASK, &first, &spend), ai.json(&ASK, &second, &spend));
    let (Ok(a), Ok(b)) = (a, b) else { panic!("a scripted call was not answered") };
    assert_eq!((a.answer.word.as_str(), b.answer.word.as_str()), ("ONE", "TWO"));
    let mut asked: Vec<String> = recorded.inputs(&ASK).iter().map(|input| input["text"].as_str().unwrap_or("").to_owned()).collect();
    asked.sort();
    assert_eq!(asked, ["one", "two"], "the recording holds what the model was asked, as the caller's JSON");
}

#[test]
#[should_panic(expected = "cannot show")]
fn a_reply_a_job_cannot_show_is_refused_when_the_script_is_written() {
    let _ = Script::new().on(&TEXT_EMBEDDING_3_SMALL, [Reply::Cut { partial: true }]);
}

#[test]
#[should_panic(expected = "scripted twice")]
fn a_job_scripted_twice_is_refused_when_the_client_is_built() {
    let script = Script::new().on(&ASK, [Reply::Throttled]).on(&ASK, [Reply::Throttled]);
    let _ = AiClient::scripted(script, clock());
}

#[tokio::test]
async fn an_ending_made_by_the_fake_carries_real_receipts_the_test_ledger_booked() {
    let ledger = FakeLedger::open();
    let spend = ledger.paying();
    let throttled = ended(&spend, Reply::Throttled, 2).await;
    assert!(matches!(throttled.reason, Reason::RetryAfter), "{:?}", throttled.reason);
    assert_eq!(throttled.receipts.len(), 2);
    let said = answered(&spend, "found it", HAIKU_5_5, 1).await;
    assert_eq!((said.answer, said.answered_by, said.receipts.len()), ("found it", HAIKU_5_5, 1));
    assert_eq!(ledger.reservations().len(), 3, "the engine's own paid request, one more row to make two, and the answered row: nothing was invented");
}

#[tokio::test]
async fn a_client_with_no_keys_asks_nobody_and_books_nothing() {
    let ledger = FakeLedger::open();
    let spend = ledger.paying();
    let ai = AiClient::without_keys(clock());
    let Err(ended) = ai.json(&ASK, &question("hello"), &spend).await else { panic!("a client with no keys answered") };
    assert!(matches!(ended.reason, Reason::OnOurSide(_)), "{:?}", ended.reason);
    assert!(ended.receipts.is_empty() && ledger.reservations().is_empty());
}

#[derive(Choices, Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Keep,
    Drop,
}

static FALLBACK: Prompt<Question, Verdict> = Prompt::new("fakes-fallback", "Keep it?", &[LUNA], 100);
static BY_PROMPT: Check<Question, Verdict> = Check::otherwise("fakes-check", "Keep it?", &FALLBACK);
static KEEP_BY_DEFAULT: Check<Question, Verdict> = Check::otherwise_answer("fakes-check", "Keep it?", Verdict::Keep);
static DROP_BY_DEFAULT: Check<Question, Verdict> = Check::otherwise_answer("fakes-check", "Keep it?", Verdict::Drop);
static NEVER_ASKS_JEV: Check<Question, Verdict> = Check::otherwise_answer("fakes-measuring", "Keep it?", Verdict::Drop).measuring("2099-12-31", 3);
static JEV_FIRST: Check<Question, Verdict> = Check::jev_first("fakes-jev-first", "Keep it?", &FALLBACK);

#[test]
fn the_key_a_decide_row_is_stored_under_is_the_stitched_string_and_moves_with_a_fixed_answer() {
    assert_eq!(BY_PROMPT.digest_with_fallback(), format!("{}|{}", BY_PROMPT.digest(), FALLBACK.digest()), "the line eleven callers wrote by hand");
    assert_eq!(KEEP_BY_DEFAULT.digest(), DROP_BY_DEFAULT.digest(), "the check's own digest is the record's, and does not hold its fallback");
    assert_ne!(KEEP_BY_DEFAULT.digest_with_fallback(), DROP_BY_DEFAULT.digest_with_fallback(), "an edited fixed answer is a different check to a stored row");
}

#[tokio::test]
async fn a_check_whose_key_for_jev_is_absent_is_answered_by_its_fallback_free() {
    let ledger = FakeLedger::open();
    let spend = ledger.paying();
    let ai = AiClient::new(Keys { openrouter: "not-used-here", typesafe: None, assemblyai: None }, clock());
    let Ok(answered) = ai.decide(&NEVER_ASKS_JEV, &question("hello"), &spend).await else { panic!("the fixed answer did not answer") };
    assert_eq!(answered.answer, Verdict::Drop);
    assert!(answered.receipts.is_empty() && ledger.reservations().is_empty());
}

static HEAR: Transcriber = Transcriber::new(&[UNIVERSAL_3_5_PRO, UNIVERSAL_2]);

#[test]
fn a_transcriber_says_what_a_call_holds_so_the_caller_copies_no_number() {
    assert_eq!(HEAR.longest_audio(), Duration::from_secs(36_000));
    assert_eq!(HEAR.longest_call(), Duration::from_secs(2_200 + 3_960));
    // The dearest model on the list is Universal-3.5 Pro at $0.21 an audio hour, so an hour holds 21 cents, and a longer stated length is cut at the list's own maximum.
    assert_eq!(HEAR.max_cost(Duration::from_secs(3_600)), Usd::cents(21));
    assert_eq!(HEAR.max_cost(Duration::from_secs(1_000_000)), HEAR.max_cost(Duration::from_secs(36_000)));
}

#[test]
fn the_room_an_input_leaves_is_what_is_left_under_the_ceiling_once_it_is_laid_out_as_it_is_sent() {
    let empty = ASK.room_left(&question(""));
    assert!(empty > 0);
    assert_eq!(ASK.room_left(&question("abc")), empty - 3);
    assert_eq!(ASK.room_left(&question(&"x".repeat(empty + 1))), 0, "over the ceiling there is no room, and the call would end InputTooBig");
}

#[tokio::test]
async fn jev_first_does_not_pay_for_a_repair() {
    let ledger = FakeLedger::open();
    let spend = ledger.paying();
    let script = Script::new()
        .on(&JEV_FIRST, [Reply::Down])
        .on(&FALLBACK, [Reply::Garbled, Reply::answer("keep")]);
    let ai = AiClient::scripted(script, clock());
    let Err(ended) = ai.decide(&JEV_FIRST, &question("test"), &spend).await else {
        panic!("jev_first did not end in error")
    };
    assert!(matches!(ended.reason, Reason::Unreadable), "wrong reason: {:?}", ended.reason);
    assert_eq!(ended.receipts.len(), 2, "expected 2 receipts (jev + first fallback), got {}", ended.receipts.len());
}
