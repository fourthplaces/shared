//! Journey 4 paid for rejected final replies without retaining their cause. Scripted vendors
//! exercise the real decoder, validator and bounded repair; no model or network is used here.
use std::collections::BTreeMap;
use std::future::IntoFuture;
use std::sync::{Arc, Mutex, PoisonError};

use ai_client::fakes::{InMemoryHistory, Reply, Script};
use ai_client::{AiClient, ChatOptions, ChatPrompt, History, Prompt, Reason, LUNA};
use budget::fakes::FakeLedger;
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tracing::field::{Field, Visit};
use tracing::instrument::WithSubscriber;
use tracing::{Event, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::Layer;

#[derive(Serialize, JsonSchema)]
struct Brief { text: String }
#[derive(Deserialize, JsonSchema)]
struct Answer { word: String }
static PLAIN: Prompt<Brief, Answer> = Prompt::new("refusal-log-plain", "Say a word.", &[LUNA], 100);
static CHAT: ChatPrompt<Brief, Answer> = Prompt::new("refusal-log-chat", "Say a word.", &[LUNA], 100)
    .with_chat(ChatOptions { max_requests: 2, largest_history: 40_000 });

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Vec<BTreeMap<String, String>>>>);
struct Fields(BTreeMap<String, String>);
impl Visit for Fields {
    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        self.0.insert(field.name().into(), format!("{value:?}"));
    }
    fn record_str(&mut self, field: &Field, value: &str) {
        self.0.insert(field.name().into(), value.into());
    }
}
impl<S: Subscriber> Layer<S> for Recorder {
    fn on_event(&self, event: &Event<'_>, _: Context<'_, S>) {
        if event.metadata().name() != "ai_client.answer_refused" { return; }
        let mut fields = Fields(BTreeMap::new());
        event.record(&mut fields);
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(fields.0);
    }
}
fn checked(a: &Answer) -> Result<(), String> {
    if a.word == "yes" { Ok(()) } else { Err("word must be yes".into()) }
}

#[tokio::test(flavor = "current_thread")]
async fn reasons_survive_successful_repairs_and_failed_repairs_for_plain_and_chat() {
    let recorder = Recorder::default();
    let subscriber = tracing_subscriber::registry().with(recorder.clone());
    async {
        let brief = Brief { text: "INPUT_PAYLOAD_SENTINEL".into() };
        let spend = FakeLedger::open().paying();
        let (clock, _) = Clock::manual(Time::UNIX_EPOCH);
        let ai = AiClient::scripted(Script::new().on(&PLAIN, [
            Reply::answer(json!({"word":"no","ignored":"REPLY_PAYLOAD_SENTINEL"})),
            Reply::answer(json!({"word":"yes"})),
        ]), clock.clone());
        let result = ai.json(&PLAIN, &brief, &spend).validate(checked).await;
        let Ok(answer) = result else { panic!("the one repair should succeed"); };
        assert_eq!(answer.answer.word, "yes");
        assert_eq!(answer.receipts.len(), 2);

        let ai = AiClient::scripted(Script::new().on(&PLAIN, [Reply::answer(json!({})), Reply::answer(json!({"word":5}))]), clock.clone());
        let Err(failed) = ai.json(&PLAIN, &brief, &spend).await else { panic!("both replies should fail decoding"); };
        assert!(matches!(failed.reason, Reason::Unreadable));
        assert_eq!(failed.receipts.len(), 2);

        let ai = AiClient::scripted(Script::new().on(&CHAT, [Reply::answer(json!({"word":"no"})), Reply::answer(json!({"word":"yes"}))]), clock);
        let history = InMemoryHistory::new();
        let Ok(opening) = CHAT.opening(&brief) else { panic!("valid opening"); };
        assert!(history.append(0, &opening).await.is_ok());
        let Ok(answer) = ai.chat(&CHAT, &history, &spend).validate(checked).await else { panic!("chat repair should succeed"); };
        assert_eq!(answer.answer.word, "yes");
        assert_eq!(answer.receipts.len(), 2);
    }.into_future().with_subscriber(subscriber).await;

    let events = recorder.0.lock().unwrap_or_else(PoisonError::into_inner);
    assert_eq!(events.len(), 4);
    assert_eq!(events.iter().filter(|e| e.get("repair").is_some_and(|v| v == "true")).count(), 1);
    assert_eq!(events.iter().filter(|e| e.get("why").is_some_and(|v| v.contains("word must be yes"))).count(), 2);
    assert_eq!(events.iter().filter(|e| e.get("why").is_some_and(|v| v.contains("missing field"))).count(), 1);
    assert_eq!(events.iter().filter(|e| e.get("why").is_some_and(|v| v.contains("integer `5`"))).count(), 1);
    assert!(events.iter().all(|e| e.get("paid_ref").is_some_and(|v| v.starts_with("Some("))));
    assert!(events.iter().all(|e| e.get("request").is_some_and(|v| v == "1")));
    assert_eq!(events.iter().filter(|e| e.get("prompt").is_some_and(|v| v == "refusal-log-chat")).count(), 1);
    assert!(!format!("{events:?}").contains("PAYLOAD_SENTINEL"));
}
