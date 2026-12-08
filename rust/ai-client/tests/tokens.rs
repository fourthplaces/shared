//! A paid reply's tokens are kept and logged beside the hold they were sized against.
//!
//! The hold is a worst case on purpose (bytes for input, the whole `max_tokens` for output), so how far it sits above reality can only be read
//! from the pair "tokens held" and "tokens the vendor counted". Before this the second half was dropped on the way back, which is why
//! `max_tokens` could not be sized from a longest real answer. These tests read the event the way a person reading the logs would.

use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use ai_client::fakes::{Reply as Say, Script};
use ai_client::{AiClient, Prompt, LUNA};
use budget::fakes::FakeLedger;
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tracing::field::{Field, Visit};
use tracing::Event;
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;

#[derive(Serialize, JsonSchema)]
struct Question {
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct Reply {
    #[allow(dead_code, reason = "decoded to prove the scripted reply was read")]
    word: String,
}

static ASK: Prompt<Question, Reply> = Prompt::new("tokens", "Say one word.", &[LUNA], 9_000);

#[derive(Default, Debug, Clone)]
struct Line {
    name: String,
    numbers: Vec<(String, u64)>,
}

impl Line {
    fn number(&self, field: &str) -> Option<u64> {
        self.numbers.iter().find(|(name, _)| name == field).map(|(_, value)| *value)
    }
}

impl Visit for Line {
    fn record_u64(&mut self, field: &Field, value: u64) {
        self.numbers.push((field.name().to_owned(), value));
    }

    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

#[derive(Clone, Default)]
struct Lines(Arc<Mutex<Vec<Line>>>);

impl<S: tracing::Subscriber> Layer<S> for Lines {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        let mut line = Line { name: event.metadata().name().to_owned(), ..Line::default() };
        event.record(&mut line);
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(line);
    }
}

fn lines() -> Lines {
    static ONCE: OnceLock<Lines> = OnceLock::new();
    ONCE.get_or_init(|| {
        let lines = Lines::default();
        if tracing::subscriber::set_global_default(tracing_subscriber::registry().with(lines.clone())).is_err() {
            panic!("a subscriber was already installed in this test binary");
        }
        lines
    })
    .clone()
}

#[tokio::test]
async fn a_paid_reply_logs_the_tokens_held_beside_the_tokens_the_vendor_counted() {
    let lines = lines();
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    let script = Script::new().on(&ASK, [Say::answer(serde_json::json!({ "word": "hello" }))]);
    let ai = AiClient::scripted(script, clock);
    let spend = FakeLedger::open().paying();
    let Ok(_) = ai.json(&ASK, &Question { text: "hello".to_owned() }, &spend).await else { panic!("the scripted ask was not answered") };

    let seen = lines.0.lock().unwrap_or_else(PoisonError::into_inner);
    let tokens: Vec<&Line> = seen.iter().filter(|l| l.name == "ai_client.tokens").collect();
    let [line] = tokens.as_slice() else { panic!("one paid reply, one line: {seen:?}") };
    // The scripted writer says it counted 120 in and 30 out (`fakes.rs`); the hold's output side is the whole cap.
    assert_eq!(line.number("used_in_tokens"), Some(120));
    assert_eq!(line.number("used_out_tokens"), Some(30));
    assert_eq!(line.number("held_out_tokens"), Some(9_000));
    assert!(line.number("held_in_tokens").is_some_and(|n| n > 0));
    assert!(seen.iter().all(|l| l.name != "ai_client.usage_missing"));
}
