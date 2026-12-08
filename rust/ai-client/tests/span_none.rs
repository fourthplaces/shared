//! The other half of tests/span_parent.rs (design 7.3): with no subscriber installed, which is how most processes and tests run, no
//! span is current, and a call behaves as it did before the task took the caller's span. This is its own test binary because
//! span_parent.rs installs the process-wide subscriber and this one must not have one.

use ai_client::fakes::{Reply as Say, Script};
use ai_client::{AiClient, Prompt, MERCURY_2_5};
use budget::fakes::FakeLedger;
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Serialize, JsonSchema)]
struct Question {
    text: String,
}

#[derive(Deserialize, JsonSchema, PartialEq, Debug)]
struct Reply {
    word: String,
}

static ASK: Prompt<Question, Reply> = Prompt::new("span-none", "Say one word.", &[MERCURY_2_5], 100);

#[tokio::test]
async fn a_call_made_with_no_span_current_answers_and_books_its_row() {
    assert!(tracing::Span::current().is_none(), "a subscriber or a span is present: this binary must run with neither");
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    let script = Script::new().on(&ASK, [Say::answer(serde_json::json!({ "word": "hello" }))]);
    let ai = AiClient::scripted(script, clock);
    let spend = FakeLedger::open().paying();
    match ai.json(&ASK, &Question { text: "hello".to_owned() }, &spend).await {
        Ok(answered) => {
            assert_eq!(answered.answer, Reply { word: "hello".to_owned() });
            assert_eq!(answered.receipts.len(), 1, "the paid request books exactly one row");
        }
        Err(unanswered) => panic!("the call did not answer: {}", unanswered.reason),
    }
}
