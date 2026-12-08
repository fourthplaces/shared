//! `Reason::trouble`: one test per arm, each reached the way a caller reaches it, through a call on the scripted client. A `Declined` has no
//! public constructor and the budget's two stops are made by the ledger, so building the arms by hand is not an option; going through the
//! call also proves the arm is one the client really produces and not one the test imagined.

use ai_client::fakes::{Reply as Say, Script};
use ai_client::{AiClient, Prompt, Reason, Trouble, Unanswered, HAIKU_5_5};
use budget::fakes::FakeLedger;
use budget::ledger::{AmbientPayer, CancelCheck, DayCap};
use budget::{Spend, Usd};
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

// One model, so the scripted steps map one to one onto how the call ends.
static ASK: Prompt<Question, Reply> = Prompt::new("trouble", "Say one word.", &[HAIKU_5_5], 100);

fn client(script: Script) -> AiClient {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    AiClient::scripted(script, clock)
}

fn question(text: &str) -> Question {
    Question { text: text.to_owned() }
}

fn answer() -> Say {
    Say::answer(serde_json::json!({ "word": "hello" }))
}

/// The arm's own name. No catch-all, so a new `Reason` breaks this file until it is given a name here, and the author who adds it is
/// standing next to the tests that need a new case.
fn arm(reason: &Reason) -> &'static str {
    match reason {
        Reason::OutOfMoney(_) => "OutOfMoney",
        Reason::BudgetStopped(_) => "BudgetStopped",
        Reason::InputTooBig => "InputTooBig",
        Reason::AnswerTooBig => "AnswerTooBig",
        Reason::Declined(_) => "Declined",
        Reason::Unreadable => "Unreadable",
        Reason::RetryAfter => "RetryAfter",
        Reason::OnOurSide(_) => "OnOurSide",
    }
}

/// The call ended in `arm_name` and that arm says `expected`. The money question is asked of the same ending, because `trouble` and
/// `money_stopped` each match every arm and nothing but this line makes them agree.
fn pinned(ended: Unanswered, arm_name: &str, expected: Trouble) {
    assert_eq!(arm(&ended.reason), arm_name, "the scripted call ended some other way: {:?}", ended.reason);
    assert_eq!(ended.trouble(), expected, "{:?}", ended.reason);
    assert_eq!(ended.money_stopped(), expected == Trouble::Money, "money_stopped and trouble disagree on {:?}", ended.reason);
}

async fn ended_by(script: Script, spend: Spend, text: &str) -> Unanswered {
    match client(script).json(&ASK, &question(text), &spend).await {
        Err(unanswered) => unanswered,
        Ok(answered) => panic!("the call was answered with {:?}, so no arm of `Reason` was reached", answered.answer.word),
    }
}

fn open(steps: Vec<Say>) -> (Script, Spend) {
    (Script::new().on(&ASK, steps), FakeLedger::open().paying())
}

#[tokio::test]
async fn every_model_declining_is_the_inputs_trouble() {
    let (script, spend) = open(vec![Say::Declined]);
    pinned(ended_by(script, spend, "hello").await, "Declined", Trouble::TheInput);
}

#[tokio::test]
async fn an_input_over_the_ceiling_is_our_limit() {
    // No step: the ceiling is checked free, before any request, so a request would panic the scripted writer.
    let too_long = "x".repeat(ASK.room_left(&question("")) + 1);
    pinned(ended_by(Script::new(), FakeLedger::open().paying(), &too_long).await, "InputTooBig", Trouble::OurLimit);
}

#[tokio::test]
async fn a_reply_cut_at_the_token_cap_is_our_limit() {
    let (script, spend) = open(vec![Say::Cut { partial: true }]);
    pinned(ended_by(script, spend, "hello").await, "AnswerTooBig", Trouble::OurLimit);
}

#[tokio::test]
async fn a_reply_nothing_can_read_is_the_models_trouble() {
    // The first ask and the one repair ask both come back unreadable.
    let (script, spend) = open(vec![Say::Garbled, Say::Garbled]);
    pinned(ended_by(script, spend, "hello").await, "Unreadable", Trouble::TheModel);
}

#[tokio::test]
async fn a_throttled_model_is_the_models_trouble() {
    let (script, spend) = open(vec![Say::Throttled]);
    pinned(ended_by(script, spend, "hello").await, "RetryAfter", Trouble::TheModel);
}

#[tokio::test]
async fn a_refused_key_is_our_setup() {
    let (script, spend) = open(vec![Say::KeyRefused]);
    pinned(ended_by(script, spend, "hello").await, "OnOurSide", Trouble::OurSetup);
}

#[tokio::test]
async fn an_allowance_too_small_for_the_hold_is_money() {
    let one_micro = Usd::from_micro_usd(1).unwrap_or_else(|_| panic!("a micro-dollar is a sum"));
    let script = Script::new().on(&ASK, [answer()]);
    pinned(ended_by(script, FakeLedger::capped(one_micro).paying(), "hello").await, "OutOfMoney", Trouble::Money);
}

#[tokio::test]
async fn a_call_the_budget_stops_before_it_goes_out_is_money() {
    let payer = AmbientPayer::named("trouble-test");
    let ledger = FakeLedger::open().ambient_payer(payer, DayCap::Unmetered);
    let cancelled = ledger.ambient(payer, CancelCheck::from_fn(|| true));
    let script = Script::new().on(&ASK, [answer()]);
    pinned(ended_by(script, cancelled, "hello").await, "BudgetStopped", Trouble::Money);
}
