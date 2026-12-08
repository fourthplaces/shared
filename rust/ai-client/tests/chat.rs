//! A chat: the same call run for several steps, with tools. Run on the scripted writer, so the real task, budget, strip-check-decode and history engine run.
//! The page's refuters: a crash resumes from the rows and runs the one call that had no result again with the same `call_number`; a null the model wrote for an
//! omitted optional reaches `execute` as an absent property; arguments that break the schema never reach `execute`.

#![allow(clippy::indexing_slicing, reason = "tests assert by panicking")]

use std::sync::{Mutex, PoisonError};

use ai_client::fakes::{InMemoryHistory, Recorded, Reply, Script};
use ai_client::{AiClient, CallEvent, ChatOptions, ChatPrompt, ChatReason, History, HistoryFailed, Observer, Prompt, Tool, ToolDefinition, ToolFailed, ValidArguments, LUNA};
use budget::fakes::FakeLedger;
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Serialize, JsonSchema)]
struct Brief {
    text: String,
}

#[derive(Deserialize, JsonSchema, PartialEq, Debug)]
struct Said {
    reply: String,
}

static AGENT: ChatPrompt<Brief, Said> = Prompt::new("chat-agent", "Help the person.", &[LUNA], 500).with_chat(ChatOptions { max_requests: 4, largest_history: 40_000 });

fn brief() -> Brief {
    Brief { text: "find the food drive".to_owned() }
}

fn said() -> Reply {
    Reply::answer(json!({ "reply": "found it" }))
}

fn client(steps: Vec<Reply>) -> AiClient {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    AiClient::scripted(Script::new().on(&AGENT, steps), clock)
}

async fn opened() -> InMemoryHistory {
    let history = InMemoryHistory::new();
    let Ok(opening) = AGENT.opening(&brief()) else { panic!("the opening was refused") };
    assert!(history.append(0, &opening).await.is_ok());
    history
}

// ---------------------------------------------------------------------------------------------------------------- a tool typed in Rust

#[derive(Deserialize, JsonSchema)]
struct EchoArguments {
    text: String,
    #[serde(default)]
    times: Option<u32>,
}

#[derive(Serialize)]
struct Echoed {
    said: String,
}

struct Echo<'a> {
    seen: &'a Mutex<Vec<(usize, String, Option<u32>)>>,
}

impl Tool for Echo<'_> {
    type Arguments = EchoArguments;
    type Output = Echoed;

    fn definition(&self) -> ToolDefinition<EchoArguments> {
        ToolDefinition::new("echo", "Say the text back.")
    }

    async fn execute(&self, arguments: EchoArguments, call_number: usize) -> Result<Echoed, ToolFailed> {
        self.seen.lock().unwrap_or_else(PoisonError::into_inner).push((call_number, arguments.text.clone(), arguments.times));
        Ok(Echoed { said: arguments.text })
    }
}

#[derive(Clone, Default)]
struct Seen(std::sync::Arc<Mutex<Vec<String>>>);

impl Seen {
    fn names(&self) -> Vec<String> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).iter().map(|line| line.split([' ', '{']).next().unwrap_or("").to_owned()).collect()
    }
}

impl Observer for Seen {
    fn observe(&self, event: &CallEvent<'_>) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).push(format!("{event:?}"));
    }
}

#[tokio::test]
async fn a_chat_runs_a_tool_the_model_called_and_answers_with_every_row_written() {
    let ai = client(vec![Reply::calls([("echo", json!({ "text": "hi", "times": null }))]), said()]);
    let spend = FakeLedger::open().paying();
    let history = opened().await;
    let seen = Mutex::new(Vec::new());
    let watch = Seen::default();
    let Ok(answered) = ai.chat(&AGENT, &history, &spend).tool(Echo { seen: &seen }).observer(watch.clone()).await else { panic!("the chat did not answer") };
    assert_eq!(answered.answer, Said { reply: "found it".to_owned() });
    assert_eq!(answered.receipts.len(), 2, "one paid request for the call, one for the answer");
    // The model wrote `"times": null` for an optional it omitted: `execute` gets it as absent, and its place in the history is call 0.
    assert_eq!(*seen.lock().unwrap_or_else(PoisonError::into_inner), [(0, "hi".to_owned(), None)]);
    assert_eq!(history.len(), 4, "the opening, the reply with its call, the result and the final answer");
    assert_eq!(
        watch.names(),
        ["ModelStarted", "AttemptPaid", "ModelAnswered", "ToolStarted", "ToolEnded", "ModelStarted", "AttemptPaid", "ModelAnswered"],
    );
}

#[tokio::test]
async fn a_chat_that_was_killed_between_two_rows_runs_the_one_call_with_no_result_again_with_the_same_number() {
    let ai = client(vec![Reply::calls([("echo", json!({ "text": "a" })), ("echo", json!({ "text": "b" }))]), said()]);
    let spend = FakeLedger::open().paying();
    let history = opened().await.crashing_at(3);
    let seen = Mutex::new(Vec::new());

    // Rows 0 to 2 land (the opening, the reply with both calls, the result of call 0); the append of call 1's result fails.
    let Err(first) = ai.chat(&AGENT, &history, &spend).tool(Echo { seen: &seen }).await else { panic!("the crash did not end the run") };
    assert!(matches!(first.reason, ChatReason::HistoryFailed(HistoryFailed::StoreBroke(_))), "{:?}", first.reason);
    assert_eq!(first.receipts.len(), 1, "the paid reply is on the receipt even though the run died");
    assert_eq!(history.len(), 3);

    history.restart();
    let Ok(second) = ai.chat(&AGENT, &history, &spend).tool(Echo { seen: &seen }).await else { panic!("the second run did not carry on") };
    assert_eq!(second.answer, Said { reply: "found it".to_owned() });
    assert_eq!(second.receipts.len(), 1, "only the request this run made");
    let numbers: Vec<(usize, String)> = seen.lock().unwrap_or_else(PoisonError::into_inner).iter().map(|(number, text, _)| (*number, text.clone())).collect();
    assert_eq!(numbers, [(0, "a".to_owned()), (1, "b".to_owned()), (1, "b".to_owned())], "call 1 ran twice, both times as call 1, and call 0 never again");

    // The answer is stored: a third run asks nobody (the script is empty, so a request would panic) and holds nothing.
    let Ok(third) = ai.chat(&AGENT, &history, &spend).tool(Echo { seen: &seen }).await else { panic!("a stored answer was not returned") };
    assert_eq!(third.answer, Said { reply: "found it".to_owned() });
    assert!(third.receipts.is_empty());
    assert_eq!(third.answered_by, LUNA);
}

#[tokio::test]
async fn a_table_out_of_order_is_not_carried_on() {
    let ai = client(vec![said()]);
    let spend = FakeLedger::open().paying();
    let history = opened().await;
    // A second user row where a reply belongs: not a table this prompt can carry on, and nothing is guessed from it.
    assert!(history.append(1, &AGENT.opening(&brief()).unwrap_or_else(|_| panic!("opening"))).await.is_ok());
    let Err(ended) = ai.chat(&AGENT, &history, &spend).await else { panic!("a table out of order was carried on") };
    assert!(matches!(ended.reason, ChatReason::Asking(_)), "{:?}", ended.reason);
    assert!(ended.receipts.is_empty());
}

/// A table in which another driver always writes the next row first.
struct Beaten(InMemoryHistory);

impl History for Beaten {
    async fn load(&self) -> Result<Vec<ai_client::Message>, HistoryFailed> {
        self.0.load().await
    }

    async fn append(&self, index: usize, message: &ai_client::Message) -> Result<(), HistoryFailed> {
        if index == 0 {
            self.0.append(index, message).await
        } else {
            Err(HistoryFailed::RowTaken)
        }
    }
}

#[tokio::test]
async fn another_driver_that_wrote_a_row_first_ends_this_one_with_its_paid_reply_on_the_receipt() {
    let ai = client(vec![said()]);
    let spend = FakeLedger::open().paying();
    let history = Beaten(opened().await);
    let Err(ended) = ai.chat(&AGENT, &history, &spend).await else { panic!("a beaten driver went on") };
    assert!(matches!(ended.reason, ChatReason::HistoryFailed(HistoryFailed::RowTaken)), "{:?}", ended.reason);
    assert_eq!(ended.receipts.len(), 1, "the reply was paid for, and the money is on the receipt");
}

// ---------------------------------------------------------------------------------------------------------------- a tool whose schema arrived at run time

struct Draw<'a> {
    definition: ToolDefinition<ValidArguments>,
    drawn: &'a Mutex<Vec<(usize, Value)>>,
}

#[derive(Serialize)]
struct Shown {
    shown: bool,
}

impl Tool for Draw<'_> {
    type Arguments = ValidArguments;
    type Output = Shown;

    fn definition(&self) -> ToolDefinition<ValidArguments> {
        self.definition.clone()
    }

    async fn execute(&self, arguments: ValidArguments, call_number: usize) -> Result<Shown, ToolFailed> {
        self.drawn.lock().unwrap_or_else(PoisonError::into_inner).push((call_number, arguments.as_json().clone()));
        Ok(Shown { shown: true })
    }
}

/// `kind` is an `enum` with no `type`, the shape that Luna refused (HTTP 400) until the copy sent to the vendor gave it one; `title` is optional and bounded.
fn render() -> ToolDefinition<ValidArguments> {
    let schema = json!({
        "type": "object",
        "properties": { "kind": { "enum": ["card", "list"] }, "title": { "type": "string", "maxLength": 10 } },
        "required": ["kind"],
    });
    ToolDefinition::from_schema("render", "Draw one part on the screen.", schema).unwrap_or_else(|why| panic!("{why}"))
}

#[tokio::test]
async fn a_null_for_an_omitted_optional_reaches_execute_as_absent_for_a_run_time_tool_too() {
    let ai = client(vec![Reply::calls([("render", json!({ "kind": "card", "title": null }))]), said()]);
    let spend = FakeLedger::open().paying();
    let history = opened().await;
    let drawn = Mutex::new(Vec::new());
    let Ok(_) = ai.chat(&AGENT, &history, &spend).tool(Draw { definition: render(), drawn: &drawn }).await else { panic!("the chat did not answer") };
    assert_eq!(*drawn.lock().unwrap_or_else(PoisonError::into_inner), [(0, json!({ "kind": "card" }))]);
}

#[tokio::test]
async fn arguments_that_break_the_schema_never_reach_execute_and_the_model_reads_why() {
    let ai = client(vec![Reply::calls([("render", json!({ "kind": "card", "title": "much too long a title" }))]), said()]);
    let spend = FakeLedger::open().paying();
    let history = opened().await;
    let drawn = Mutex::new(Vec::new());
    let watch = Seen::default();
    let Ok(answered) = ai.chat(&AGENT, &history, &spend).tool(Draw { definition: render(), drawn: &drawn }).observer(watch.clone()).await else { panic!("the chat did not answer") };
    assert!(drawn.lock().unwrap_or_else(PoisonError::into_inner).is_empty(), "execute ran on arguments that break the schema");
    assert_eq!(answered.receipts.len(), 2, "the refusal cost a request: the model was asked again");
    assert!(watch.names().iter().any(|name| name == "ArgumentsRefused"), "{:?}", watch.names());
    assert!(!watch.names().iter().any(|name| name == "ToolStarted"), "a refused call is not a started tool");
    assert_eq!(history.len(), 4, "the refusal is a result row the model reads, like any other");
}

#[tokio::test]
async fn a_tool_the_model_invented_is_answered_and_not_run() {
    let ai = client(vec![Reply::calls([("no_such_tool", json!({}))]), said()]);
    let spend = FakeLedger::open().paying();
    let history = opened().await;
    let seen = Mutex::new(Vec::new());
    let Ok(_) = ai.chat(&AGENT, &history, &spend).tool(Echo { seen: &seen }).await else { panic!("the chat did not answer") };
    assert!(seen.lock().unwrap_or_else(PoisonError::into_inner).is_empty());
    assert_eq!(history.len(), 4);
}

struct Broken;

impl Tool for Broken {
    type Arguments = EchoArguments;
    type Output = Echoed;

    fn definition(&self) -> ToolDefinition<EchoArguments> {
        ToolDefinition::new("broken", "Always breaks.")
    }

    async fn execute(&self, _arguments: EchoArguments, _call_number: usize) -> Result<Echoed, ToolFailed> {
        Err(ToolFailed::from_cause("the database is down"))
    }
}

#[tokio::test]
async fn a_tool_that_breaks_on_our_side_ends_the_chat_and_the_model_is_told_nothing() {
    let ai = client(vec![Reply::calls([("broken", json!({ "text": "x" }))])]);
    let spend = FakeLedger::open().paying();
    let history = opened().await;
    let Err(ended) = ai.chat(&AGENT, &history, &spend).tool(Broken).await else { panic!("a broken tool did not end the chat") };
    assert!(matches!(ended.reason, ChatReason::ToolFailed(_)), "{:?}", ended.reason);
    assert_eq!(ended.receipts.len(), 1);
    assert_eq!(history.len(), 2, "no result row: the model was told nothing, and the next run runs the call again");
    assert_eq!(ended.trouble(), ai_client::Trouble::OurSetup);
}

#[tokio::test]
async fn two_tools_with_one_name_are_refused_before_any_hold() {
    let ai = client(Vec::new());
    let spend = FakeLedger::open().paying();
    let history = opened().await;
    let seen = Mutex::new(Vec::new());
    let Err(ended) = ai.chat(&AGENT, &history, &spend).tool(Echo { seen: &seen }).tool(Echo { seen: &seen }).await else { panic!("two tools with one name ran") };
    assert!(ended.receipts.is_empty());
    assert_eq!(ended.trouble(), ai_client::Trouble::OurSetup);
}

// ---------------------------------------------------------------------------------------------------------------- what the model is shown

/// Two requests, so the second is the last: its tools are still listed (a conversation that holds calls must name them) but barred.
static SHORT: ChatPrompt<Brief, Said> = Prompt::new("chat-short", "Help the person.", &[LUNA], 500).with_chat(ChatOptions { max_requests: 2, largest_history: 40_000 });

fn recording_client(job: &ChatPrompt<Brief, Said>, steps: Vec<Reply>) -> (AiClient, Recorded) {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    let (script, recorded) = Script::new().on(job, steps).recording();
    (AiClient::scripted(script, clock), recorded)
}

#[tokio::test]
async fn the_last_request_goes_out_with_the_tools_barred_and_a_runtime_schema_is_sent_with_a_type_beside_its_enum() {
    let (ai, recorded) = recording_client(&SHORT, vec![Reply::calls([("render", json!({ "kind": "card" }))]), said()]);
    let spend = FakeLedger::open().paying();
    let history = InMemoryHistory::new();
    assert!(history.append(0, &SHORT.opening(&brief()).unwrap_or_else(|_| panic!("opening"))).await.is_ok());
    let drawn = Mutex::new(Vec::new());
    let Ok(_) = ai.chat(&SHORT, &history, &spend).tool(Draw { definition: render(), drawn: &drawn }).await else { panic!("the chat did not answer") };
    let bodies = recorded.bodies();
    assert_eq!(bodies.len(), 2);
    assert_eq!(bodies[0]["tool_choice"], json!("auto"));
    assert_eq!(bodies[1]["tool_choice"], json!("none"), "max_requests is never an ending: the last request is asked, with the tools barred");
    // The copy sent to the vendor, as it left: Luna's 400 was `schema must have a 'type' key` at an enum with none.
    let parameters = &bodies[0]["tools"][0]["function"]["parameters"];
    assert_eq!(parameters["properties"]["kind"]["type"], json!("string"));
    assert_eq!(parameters["properties"]["title"]["anyOf"][1], json!({ "type": "null" }), "an optional property is sent nullable");
    assert_eq!(bodies[0]["tools"][0]["function"]["strict"], json!(true));
    // The second request holds the first reply with its call, and the result: a conversation that names a tool it was never offered is refused by vendors.
    let roles: Vec<&str> = bodies[1]["messages"].as_array().unwrap_or_else(|| panic!("messages")).iter().filter_map(|m| m["role"].as_str()).collect();
    assert_eq!(roles, ["system", "user", "assistant", "tool"]);
}

#[tokio::test]
async fn a_run_that_was_killed_and_resumed_asks_the_second_request_with_the_same_words_as_one_that_was_not() {
    let steps = || vec![Reply::calls([("echo", json!({ "text": "a" })), ("echo", json!({ "text": "b" }))]), said()];
    let seen = Mutex::new(Vec::new());

    let (ai, uninterrupted) = recording_client(&AGENT, steps());
    let spend = FakeLedger::open().paying();
    let history = opened().await;
    assert!(ai.chat(&AGENT, &history, &spend).tool(Echo { seen: &seen }).await.is_ok());

    let (ai, resumed) = recording_client(&AGENT, steps());
    let history = opened().await.crashing_at(3);
    assert!(ai.chat(&AGENT, &history, &spend).tool(Echo { seen: &seen }).await.is_err());
    history.restart();
    assert!(ai.chat(&AGENT, &history, &spend).tool(Echo { seen: &seen }).await.is_ok());

    assert_eq!(resumed.bodies().len(), 2);
    assert_eq!(resumed.bodies()[1], uninterrupted.bodies()[1], "a resumed chat must not change the words of a request that is paid for");
}
