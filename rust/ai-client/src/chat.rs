//! A chat: the same call run for several steps. The caller keeps its conversation in a table of its own (`History`), hands over its tools, and writes one
//! line; ai-client asks the model, runs the tools, writes each message down BEFORE acting on it, and stops at the cap. The caller never sees a message list, a
//! position, a pending call or a retry rule.
//!
//! One path, fresh or after a crash: the engine reads the stored rows and does whatever they say next. Run the calls that have no result, ask the model, or
//! return the answer that is already stored. So a crash needs no recovery code: it is the same line run again.

use std::borrow::Cow;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use budget::{PaidRef, Spend, Usd};
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::answer::{Answered, JobReason, OurSide, Reason, Trouble, Unanswered};
use crate::attempt::{Ctx, Gone};
use crate::call::{CallEvent, Plumbing, Watch};
use crate::client::AiClient;
use crate::json::{accept_any, ask_models, decode_stored, judge_chat, Accept, Ask, Asker, Got, Shown};
use crate::layout;
use crate::models::{Billing, Model};
use crate::money::{reservation_for, CEILING};
use crate::prompt::Prompt;
use crate::seal::{self, Reasoned};
use crate::tool::{ErasedTool, OverOutputLimit, Ran, ToolFailed, ToolSchema};
use crate::vendor::{Called, Tools, WriteReply};

/// One message of a conversation as it is stored: the caller keeps it as JSON in a row and never reads it. The shape is a stored wire shape, so a change to it is a
/// change to every history already written; the fields carry what resuming needs and nothing a caller could be tempted to read.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "role", rename_all = "snake_case")]
pub(crate) enum Turn {
    /// The opening, laid out as a plain call lays out its input, and written once with the turn's own row.
    User { text: String },
    /// An accepted reply: the words as the model wrote them, the tool calls it made (none for a final answer), and the model that wrote it, which a resumed chat
    /// reports as `answered_by` without asking again.
    Assistant {
        text: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        calls: Vec<Called>,
        by: String,
    },
    /// What a tool answered, for the call with this vendor id: the one place the id is used, because a vendor wants it back beside the result.
    ToolResult { call_id: String, text: String },
}

/// A stored message. Private inside: the caller stores it as JSON and never reads it, so a field can be added later without touching the public API.
#[derive(Clone, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Message(Turn);

/// The words of a message are the caller's own conversation: not printed by a `Debug` that ends up in a log.
impl fmt::Debug for Message {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Message(..)")
    }
}

/// The caller's table for ONE conversation: ai-client keeps no list of its own. Each message is written before anything acts on it, so a crash resumes from the rows
/// and a run that the caller's `max_run` aborted loses nothing but the request in flight.
pub trait History: Send + Sync {
    /// Oldest first.
    fn load(&self) -> impl Future<Output = Result<Vec<Message>, HistoryFailed>> + Send;

    /// Durable before it returns. `index` is the driver's own count of rows, which the caller's own `PRIMARY KEY (agent, turn, seq)` says for free: a row already at
    /// `index` is `RowTaken`, another driver having written it first (memo aborts a job at `max_run` and another runner takes over, so two drivers are real).
    fn append(&self, index: usize, message: &Message) -> impl Future<Output = Result<(), HistoryFailed>> + Send;
}

/// The table broke, or another driver wrote that row first.
#[derive(Debug)]
pub enum HistoryFailed {
    /// Another driver wrote the row at `index` first and carries on: the caller stops quietly.
    RowTaken,
    /// The table broke. The cause rides out as `source()`.
    StoreBroke(Box<dyn Error + Send + Sync>),
}

/// Fixed words: the cause can carry a database's address or a row.
impl fmt::Display for HistoryFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HistoryFailed::RowTaken => f.write_str("another driver already wrote that row"),
            HistoryFailed::StoreBroke(_) => f.write_str("the history store broke"),
        }
    }
}

impl Error for HistoryFailed {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            HistoryFailed::RowTaken => None,
            HistoryFailed::StoreBroke(cause) => Some(cause.as_ref()),
        }
    }
}

/// How a chat ends when it gave no answer: whatever a plain call can end in, or one of the two things a chat adds. The eight arms of `Reason` are not copied a
/// fourth time. Hitting `max_requests` is never an ending: the last request goes out with the tools barred.
#[derive(Debug)]
pub enum ChatReason {
    Asking(Reason),
    /// One of the caller's tools broke on our side, or answered over its output limit; the model was told nothing.
    ToolFailed(ToolFailed),
    /// The table broke, or `RowTaken`: another driver is carrying on.
    HistoryFailed(HistoryFailed),
}

impl Reasoned for ChatReason {
    fn trouble(&self) -> Trouble {
        match self {
            ChatReason::Asking(reason) => reason.trouble(),
            ChatReason::ToolFailed(failed) => failed.trouble(),
            ChatReason::HistoryFailed(_) => Trouble::OurSetup,
        }
    }
}

impl JobReason for ChatReason {}

impl fmt::Display for ChatReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ChatReason::Asking(reason) => fmt::Display::fmt(reason, f),
            ChatReason::ToolFailed(failed) => write!(f, "on our side: {failed}"),
            ChatReason::HistoryFailed(failed) => write!(f, "on our side: {failed}"),
        }
    }
}

/// The two numbers a chat needs, named at the call site with no default. `largest_*` is bytes, `longest_*` is time, `max_*` is a count.
#[derive(Debug, Clone, Copy)]
pub struct ChatOptions {
    /// How many times the model is asked at most, the last one included. The last goes out with the tools barred, so 6 means at most five rounds of tools.
    /// Counted by the replies already in the history, so a restart cannot reset it.
    pub max_requests: u8,
    /// The most bytes any request body may hold (the opening, the replies, the results, the system text, the schemas and the tools). A body over it ends the chat
    /// `InputTooBig`, free, before any hold, and the money a chat can ever hold is priced at it (`ChatPrompt::max_cost`).
    pub largest_history: usize,
}

/// A chat prompt IS a `Prompt` plus its options: nothing retyped. Made with `Prompt::with_chat`.
pub struct ChatPrompt<I, O> {
    pub(crate) prompt: Prompt<I, O>,
    options: ChatOptions,
}

impl<I, O> Prompt<I, O> {
    pub const fn with_chat(self, options: ChatOptions) -> ChatPrompt<I, O> {
        ChatPrompt { prompt: self, options }
    }
}

impl<I: Serialize + JsonSchema + Sync, O> ChatPrompt<I, O> {
    /// The opening message, laid out as a plain call lays out its input. Free. The caller stores it WITH its turn row, in one transaction, so a turn is never a row
    /// with no words, and a paid request is never asked again with different ones (`now` and a day's budget move between runs).
    pub fn opening(&self, input: &I) -> Result<Message, Unanswered<ChatReason>> {
        let laid = match seal::Asked::lay_out(input) {
            Ok(laid) => laid,
            Err(reason) => return Err(Unanswered::new(ChatReason::Asking(reason), Vec::new())),
        };
        if laid.user.len() > self.options.largest_history {
            return Err(Unanswered::new(ChatReason::Asking(Reason::InputTooBig), Vec::new()));
        }
        Ok(Message(Turn::User { text: laid.user }))
    }
}

impl<I, O> ChatPrompt<I, O> {
    /// The longest ONE `chat` call can run, as `Prompt::longest_call` is for one `json` call: every request may ask each listed model twice. memo's `max_run` must cover it.
    pub fn longest_call(&self) -> Duration {
        self.prompt.longest_call() * u32::from(self.options.max_requests)
    }

    /// What a chat can hold at most: every request, every listed model asked twice, each priced at `largest_history` bytes of input and the whole `max_tokens` of output.
    /// Never low, because a body over `largest_history` is refused before any hold. It prices model requests ONLY: a paying tool's own cost is its caller's gate.
    pub fn max_cost(&self) -> Usd {
        let mut total = Usd::ZERO;
        let tokens_in = u64::try_from(self.options.largest_history).unwrap_or(u64::MAX);
        for model in self.prompt.models() {
            // A model with no price on file cannot be bounded, and a gate that is told it costs the ceiling never admits it: the safe way to be wrong.
            let held = match model.billing() {
                Billing::Metered(rates) => reservation_for(*rates, tokens_in, u64::from(self.prompt.max_tokens())).unwrap_or(CEILING),
                Billing::PerAudioHour(_) | Billing::NotBilled => CEILING,
            };
            for _ in 0..(u32::from(self.options.max_requests) * 2) {
                total = total.checked_add(held).unwrap_or(CEILING);
            }
        }
        total
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// The engine
// ---------------------------------------------------------------------------------------------------------------------------------

/// What the stored rows say to do next.
enum Position {
    /// The last row is the opening or a tool's result that finishes a reply's calls: ask the model.
    Ask,
    /// A reply's calls stopped part way: run the rest, in order.
    Run(Vec<Pending>),
    /// The last row is an answer: nothing to ask, nothing to run.
    Finished { text: String, by: String },
}

struct Pending {
    /// Every tool call in the history counted from 0: fixed once the call is stored, so a tool can key its work by it.
    call_number: usize,
    called: Called,
}

struct Parsed {
    position: Position,
    /// How many replies the history holds: the request the next ask is, less one.
    replies: usize,
}

/// Reads the rows in order: the opening, then each reply followed by one result per call in the reply's order. `None` is rows out of that order (no opening, a
/// row where a result should be, rows after the final answer): the table is not one of ours, and nothing is guessed from it.
fn parse(rows: &[Turn]) -> Option<Parsed> {
    let mut at = match rows.first()? {
        Turn::User { .. } => 1,
        Turn::Assistant { .. } | Turn::ToolResult { .. } => return None,
    };
    let (mut replies, mut call_number) = (0_usize, 0_usize);
    loop {
        let Some(row) = rows.get(at) else { return Some(Parsed { position: Position::Ask, replies }) };
        let Turn::Assistant { text, calls, by } = row else { return None };
        replies += 1;
        if calls.is_empty() {
            return if at + 1 == rows.len() { Some(Parsed { position: Position::Finished { text: text.clone(), by: by.clone() }, replies }) } else { None };
        }
        let mut done = 0;
        for (k, called) in calls.iter().enumerate() {
            match rows.get(at + 1 + k) {
                Some(Turn::ToolResult { call_id, .. }) if *call_id == called.id => done += 1,
                Some(_) => return None,
                None => break,
            }
        }
        if done < calls.len() {
            let pending = calls.iter().enumerate().skip(done).map(|(k, called)| Pending { call_number: call_number + k, called: called.clone() }).collect();
            return Some(Parsed { position: Position::Run(pending), replies });
        }
        at += 1 + calls.len();
        call_number += calls.len();
    }
}

/// A tool the engine will offer: its name, the tool, and its compiled schema. Built once, before any request, from tools whose schemas were accepted: a tool whose
/// schema was refused has no way to be run.
struct Offered<'t> {
    name: &'t str,
    tool: &'t dyn ErasedTool,
    schema: Arc<ToolSchema>,
}

fn offer<'t>(tools: &'t [Box<dyn ErasedTool + '_>]) -> Result<Vec<Offered<'t>>, OurSide> {
    let mut offered: Vec<Offered<'t>> = Vec::with_capacity(tools.len());
    for tool in tools {
        let name = tool.name();
        if offered.iter().any(|other| other.name == name) {
            return Err(OurSide::DUPLICATE_TOOL);
        }
        match tool.schema() {
            Ok(schema) => offered.push(Offered { name, tool: tool.as_ref(), schema }),
            Err(refused) => {
                tracing::error!(name: "ai_client.tool_schema_refused", tool = name, why = %refused);
                return Err(OurSide::TOOL_REFUSED);
            }
        }
    }
    Ok(offered)
}

fn refuse(why: OurSide, receipts: Vec<PaidRef>) -> Unanswered<ChatReason> {
    Unanswered::new(ChatReason::Asking(Reason::OnOurSide(why)), receipts)
}

/// Writes one message down and only then lets the engine act on it. A row already at that index is another driver's.
async fn store_row<H: History>(history: &H, rows: &mut Vec<Turn>, turn: Turn) -> Result<(), HistoryFailed> {
    history.append(rows.len(), &Message(turn.clone())).await?;
    rows.push(turn);
    Ok(())
}

pub(crate) async fn run<I, O, H>(client: &AiClient, job: &ChatPrompt<I, O>, history: &H, spend: &Spend, plumbing: Plumbing<'_, crate::call::Chat<O>>) -> Result<Answered<O>, Unanswered<ChatReason>>
where
    I: Sync,
    O: DeserializeOwned + JsonSchema + Send,
    H: History,
{
    let Plumbing { validate, observer, tools } = plumbing;
    let watch = Watch::new(observer);
    let mut gone = Gone::new();
    let ctx = Ctx { client, spend, gone: &gone, watch: &watch };
    let end = carry_on(&ctx, job, history, &tools, validate.as_deref()).await;
    gone.finish();
    end
}

async fn carry_on<I, O, H>(ctx: &Ctx<'_>, job: &ChatPrompt<I, O>, history: &H, tools: &[Box<dyn ErasedTool + '_>], check: Option<&Accept<'_, O>>) -> Result<Answered<O>, Unanswered<ChatReason>>
where
    O: DeserializeOwned + JsonSchema + Send,
    H: History,
{
    let inner = ctx.client.inner();
    let ChatOptions { max_requests, largest_history } = job.options;
    let max_requests = usize::from(max_requests);

    // Free refusals, before any hold.
    if let Some(first) = job.prompt.models().first() {
        let vendor = inner.writer.vendor_for(first);
        if inner.windows.is_shut(vendor) {
            return Err(refuse(OurSide::WINDOW_SHUT, Vec::new()));
        }
        if let Err(why) = inner.writer.ready_for(first) {
            return Err(refuse(why, Vec::new()));
        }
    }
    // With a tool, the last request is sent with the tools barred, so one request is a chat that can never call it.
    if max_requests == 0 || (!tools.is_empty() && max_requests < 2) {
        return Err(refuse(OurSide::TOO_FEW_REQUESTS, Vec::new()));
    }
    if largest_history > job.prompt.largest_input() {
        return Err(refuse(OurSide::HISTORY_LIMIT_TOO_LARGE, Vec::new()));
    }
    let offered = match offer(tools) {
        Ok(offered) => offered,
        Err(why) => return Err(refuse(why, Vec::new())),
    };
    let wire: Vec<_> = offered.iter().map(|o| o.schema.offered(o.name, o.tool.description())).collect();

    let mut rows: Vec<Turn> = match history.load().await {
        Ok(rows) => rows.into_iter().map(|message| message.0).collect(),
        Err(failed) => return Err(Unanswered::new(ChatReason::HistoryFailed(failed), Vec::new())),
    };
    let accept = check.unwrap_or(&accept_any::<O>);
    let mut receipts: Vec<PaidRef> = Vec::new();

    loop {
        let Some(parsed) = parse(&rows) else { return Err(refuse(OurSide::HISTORY_UNUSABLE, receipts)) };
        match parsed.position {
            Position::Finished { text, by } => {
                // A stored final answer is read again and held to the check again: a deploy may have changed the prompt or the list since it was written, and then the
                // answer is not one this code would accept. Zero requests, zero holds.
                let Some(model) = job.prompt.models().iter().find(|model| model.slug() == by) else { return Err(refuse(OurSide::HISTORY_UNUSABLE, receipts)) };
                let Some(answer) = decode_stored::<O>(&text, accept) else { return Err(refuse(OurSide::HISTORY_UNUSABLE, receipts)) };
                return Ok(Answered::new(answer, *model, receipts));
            }
            Position::Run(pending) => {
                for Pending { call_number, called } in pending {
                    let text = match run_one(ctx, &offered, &called, call_number).await {
                        Ok(text) => text,
                        Err(failed) => return Err(Unanswered::new(ChatReason::ToolFailed(failed), receipts)),
                    };
                    let result = Turn::ToolResult { call_id: called.id, text };
                    if let Err(failed) = store_row(history, &mut rows, result).await {
                        return Err(Unanswered::new(ChatReason::HistoryFailed(failed), receipts));
                    }
                }
            }
            Position::Ask => {
                let request = parsed.replies + 1;
                let last = request >= max_requests;
                let callable = !offered.is_empty() && !last;
                let tools_wire = (!offered.is_empty()).then(|| Arc::new(Tools { offered: wire.clone(), callable }));
                let shown = Shown { turns: Arc::from(rows.clone()), picture: None, cached_prefix: None, tools: tools_wire, input: None };
                let ask = Ask { operation: "chat", repair_operation: "chat_repair", asker: Asker::Prompt, request, largest_body: Some(largest_history) };
                let judge = move |model: &Model, reply: &WriteReply| judge_chat::<O>(model, reply, accept, callable);
                let replied = match ask_models(ctx, &job.prompt, shown, &judge, ask).await {
                    Ok(replied) => replied,
                    Err(unanswered) => {
                        receipts.extend(unanswered.receipts);
                        return Err(Unanswered::new(ChatReason::Asking(unanswered.reason), receipts));
                    }
                };
                receipts.extend(replied.receipts);
                let by = replied.answered_by.slug().to_owned();
                match replied.value {
                    Got::Calls(calls) => {
                        let turn = Turn::Assistant { text: replied.text, calls, by };
                        if let Err(failed) = store_row(history, &mut rows, turn).await {
                            return Err(Unanswered::new(ChatReason::HistoryFailed(failed), receipts));
                        }
                    }
                    Got::Final(answer) => {
                        let turn = Turn::Assistant { text: replied.text, calls: Vec::new(), by };
                        if let Err(failed) = store_row(history, &mut rows, turn).await {
                            return Err(Unanswered::new(ChatReason::HistoryFailed(failed), receipts));
                        }
                        return Ok(Answered::new(answer, replied.answered_by, receipts));
                    }
                }
            }
        }
    }
}

/// How much of the model's own words are repeated back to it in a refusal.
const ECHO: usize = 120;

fn clipped(text: &str) -> String {
    text.chars().take(ECHO).collect()
}

/// Runs one stored call and returns the words the model reads next. A tool that does not exist and arguments that do not fit are answered to the model in our
/// words, count as a request (the reply that held them already did), fire `ArgumentsRefused` and never reach `execute`. `Err` is OUR side breaking, or an answer
/// over its tool's limit: the chat ends and the model is told nothing.
async fn run_one(ctx: &Ctx<'_>, offered: &[Offered<'_>], called: &Called, call_number: usize) -> Result<String, ToolFailed> {
    let watch = ctx.watch;
    let Some(one) = offered.iter().find(|candidate| candidate.name == called.name) else {
        watch.emit(&CallEvent::ArgumentsRefused { name: &called.name, call_number });
        let names: Vec<&str> = offered.iter().map(|candidate| candidate.name).collect();
        let words = format!("There is no tool called `{}`. The tools are: {}.", clipped(&called.name), names.join(", "));
        return Ok(layout::shown(&words).into_owned());
    };
    let started = || watch.emit(&CallEvent::ToolStarted { name: one.name, call_number });
    let ran = one.tool.run(&one.schema, &called.arguments, call_number, &started).await;
    match ran {
        Ran::Output(mut value) => {
            shown_json(&mut value);
            let text = value.to_string();
            if let Some(limit) = one.tool.output_limit().filter(|limit| text.len() > *limit) {
                watch.emit(&CallEvent::ToolEnded { name: one.name, call_number, failed: true });
                return Err(ToolFailed::from_cause(OverOutputLimit { tool: one.name.to_owned(), actual: text.len(), limit }));
            }
            watch.emit(&CallEvent::ToolEnded { name: one.name, call_number, failed: false });
            Ok(text)
        }
        Ran::Refused(why) => {
            watch.emit(&CallEvent::ArgumentsRefused { name: one.name, call_number });
            let words = format!("The arguments for `{}` were refused: {} Send the call again with arguments that fit its schema.", one.name, clipped_words(&why));
            Ok(layout::shown(&words).into_owned())
        }
        Ran::Failed(failed) => {
            watch.emit(&CallEvent::ToolEnded { name: one.name, call_number, failed: true });
            Err(failed)
        }
    }
}

fn clipped_words(why: &str) -> String {
    why.chars().take(ECHO * 4).collect()
}

/// A tool's output goes back to the model as text it will read, and text from a page must not close or open a tag round it: every string in it, and every key,
/// goes through the same `shown` the user block does.
fn shown_json(value: &mut Value) {
    match value {
        Value::String(text) => {
            if let Cow::Owned(safe) = layout::shown(text) {
                *text = safe;
            }
        }
        Value::Array(items) => items.iter_mut().for_each(shown_json),
        Value::Object(map) => {
            for (key, mut inner) in std::mem::take(map) {
                shown_json(&mut inner);
                map.insert(layout::shown(&key).into_owned(), inner);
            }
        }
        Value::Null | Value::Bool(_) | Value::Number(_) => {}
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, reason = "unit tests assert by panicking")]
    use super::*;

    /// A tool's output limit, run through the real engine on the scripted writer: the escaping, the check and the history are the ones a chat uses, and no model is asked.
    mod output_limit {
        use std::sync::Mutex;

        use budget::fakes::FakeLedger;
        use clock::{Clock, Time};
        use serde_json::json;

        use super::*;
        use crate::fakes::{InMemoryHistory, Reply, Script};
        use crate::tool::{Tool, ToolArguments, ToolDefinition, ValidArguments};
        use crate::{ChatOptions, Observer, LUNA};

        #[derive(Serialize, JsonSchema)]
        struct Brief {
            text: String,
        }

        #[derive(Deserialize, JsonSchema)]
        struct Said {
            #[expect(dead_code, reason = "the schema needs the field, and these tests read how the chat ended")]
            reply: String,
        }

        static AGENT: ChatPrompt<Brief, Said> = Prompt::new("chat-agent", "Help the person.", &[LUNA], 500).with_chat(ChatOptions { max_requests: 4, largest_history: 40_000 });

        #[derive(Deserialize, JsonSchema)]
        struct NoArguments {}

        /// Hands back a clone of the definition it holds, as a tool that holds one does, so a limit a clone dropped would fail every limited case here.
        struct Gives<A> {
            answer: Value,
            definition: ToolDefinition<A>,
        }

        impl<A: ToolArguments> Tool for Gives<A> {
            type Arguments = A;
            type Output = Value;

            fn definition(&self) -> ToolDefinition<A> {
                self.definition.clone()
            }

            async fn execute(&self, _arguments: A, _call_number: usize) -> Result<Value, ToolFailed> {
                Ok(self.answer.clone())
            }
        }

        /// Each call answers the next value, so one reply can call it twice.
        struct GivesInTurn(Vec<Value>, Option<usize>);

        impl Tool for GivesInTurn {
            type Arguments = NoArguments;
            type Output = Value;

            fn definition(&self) -> ToolDefinition<NoArguments> {
                let definition = ToolDefinition::new("gives", "Give the answer.");
                self.1.map_or(definition.clone(), |bytes| definition.with_output_limit(bytes))
            }

            async fn execute(&self, _arguments: NoArguments, call_number: usize) -> Result<Value, ToolFailed> {
                Ok(self.0[call_number].clone())
            }
        }

        /// A caller's tool breaking, with whatever words its cause carries, under a limit it never reached.
        struct Breaks(&'static str);

        impl Tool for Breaks {
            type Arguments = NoArguments;
            type Output = Value;

            fn definition(&self) -> ToolDefinition<NoArguments> {
                ToolDefinition::new("gives", "Give the answer.").with_output_limit(4000)
            }

            async fn execute(&self, _arguments: NoArguments, _call_number: usize) -> Result<Value, ToolFailed> {
                Err(ToolFailed::from_cause(self.0))
            }
        }

        fn gives(answer: &Value, limit: Option<usize>) -> Gives<NoArguments> {
            let definition = ToolDefinition::new("gives", "Give the answer.");
            Gives { answer: answer.clone(), definition: limit.map_or(definition.clone(), |bytes| definition.with_output_limit(bytes)) }
        }

        #[derive(Clone, Default)]
        struct Endings(Arc<Mutex<Vec<bool>>>);

        impl Observer for Endings {
            fn observe(&self, event: &CallEvent<'_>) {
                if let CallEvent::ToolEnded { failed, .. } = event {
                    self.0.lock().unwrap().push(*failed);
                }
            }
        }

        struct Chatted {
            ended: Result<Answered<Said>, Unanswered<ChatReason>>,
            stored: Vec<String>,
            endings: Vec<bool>,
        }

        async fn chat<T: Tool>(tool: T) -> Chatted {
            chat_on(tool, Reply::calls([("gives", json!({}))])).await
        }

        async fn chat_on<T: Tool>(tool: T, first: Reply) -> Chatted {
            let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
            let ai = AiClient::scripted(Script::new().on(&AGENT, vec![first, Reply::answer(json!({ "reply": "done" }))]), clock);
            let spend = FakeLedger::open().paying();
            let history = InMemoryHistory::new();
            history.append(0, &AGENT.opening(&Brief { text: "go".to_owned() }).unwrap()).await.unwrap();
            let endings = Endings::default();
            let ended = ai.chat(&AGENT, &history, &spend).tool(tool).observer(endings.clone()).await;
            let stored = history.load().await.unwrap().into_iter().filter_map(|Message(turn)| if let Turn::ToolResult { text, .. } = turn { Some(text) } else { None }).collect();
            let endings = endings.0.lock().unwrap().clone();
            Chatted { ended, stored, endings }
        }

        #[track_caller]
        fn over_its_limit(chatted: &Chatted, actual: usize, limit: usize) {
            assert_over_limit(chatted, actual, limit);
            assert!(chatted.stored.is_empty(), "nothing of the answer is stored");
            assert_eq!(chatted.endings, [true], "the only ending heard is the failure");
        }

        #[track_caller]
        fn assert_over_limit(chatted: &Chatted, actual: usize, limit: usize) {
            let Err(ended) = &chatted.ended else { panic!("the chat must end unanswered") };
            let ChatReason::ToolFailed(failed) = &ended.reason else { panic!("the chat must end ToolFailed") };
            assert_eq!(failed.source().unwrap().to_string(), format!("`gives` answered {actual} bytes, more than its limit of {limit}"));
            assert_eq!(ended.trouble(), Trouble::OurLimit, "a size against our own limit, so a person waiting is told and not left owed");
            assert_eq!(ended.receipts.len(), 1, "the reply that called the tool, and no second request");
        }

        #[tokio::test]
        async fn an_answer_that_fits_as_the_tool_wrote_it_but_not_as_the_model_reads_it_ends_the_chat() {
            let answer = json!({ "words": "<a".repeat(1000) });
            assert_eq!(answer.to_string().len(), 2012, "a count of what the tool wrote would pass it");
            over_its_limit(&chat(gives(&answer, Some(4000))).await, 4012, 4000);
        }

        /// None of these is the case the limit was written for: each is a way the bytes the model reads differ from the characters a caller would count.
        #[tokio::test]
        async fn the_limit_counts_the_bytes_of_the_final_json_at_its_exact_edge() {
            for (answer, final_bytes) in [
                (json!({ "words": "é".repeat(1000) }), 2012),
                (json!({ "words": "\"".repeat(1000) }), 2012),
                (json!({ "words": "< ".repeat(1000) }), 2012),
                (json!({ "<a".repeat(1000): 1 }), 4006),
            ] {
                let at_the_limit = chat(gives(&answer, Some(final_bytes))).await;
                assert!(at_the_limit.ended.is_ok(), "an answer of exactly the limit passes");
                assert_eq!(at_the_limit.stored.iter().map(String::len).collect::<Vec<_>>(), [final_bytes]);
                assert_eq!(at_the_limit.endings, [false]);
                over_its_limit(&chat(gives(&answer, Some(final_bytes - 1))).await, final_bytes, final_bytes - 1);
            }
        }

        #[tokio::test]
        async fn the_text_stored_is_the_text_that_was_checked() {
            let chatted = chat(gives(&json!({ "words": "<a".repeat(1000) }), Some(4012))).await;
            assert_eq!(chatted.stored, [format!("{{\"words\":\"{}\"}}", "\u{2039}a".repeat(1000))]);
        }

        #[tokio::test]
        async fn a_tool_with_no_limit_is_stored_whatever_its_size() {
            let chatted = chat(gives(&json!({ "words": "<a".repeat(5_000) }), None)).await;
            assert!(chatted.ended.is_ok());
            assert_eq!(chatted.stored.iter().map(String::len).collect::<Vec<_>>(), [20_012]);
            assert_eq!(chatted.endings, [false]);
        }

        #[tokio::test]
        async fn a_tool_declared_at_run_time_has_no_limit_until_it_is_given_one() {
            let answer = json!({ "words": "<a".repeat(1000) });
            let declared = ToolDefinition::<ValidArguments>::from_schema("gives", "Give the answer.", json!({ "type": "object", "properties": {} })).unwrap();
            assert!(chat(Gives { answer: answer.clone(), definition: declared.clone() }).await.ended.is_ok());
            over_its_limit(&chat(Gives { answer, definition: declared.with_output_limit(4000) }).await, 4012, 4000);
        }

        #[tokio::test]
        async fn a_limit_of_nothing_holds_the_smallest_answer() {
            over_its_limit(&chat(gives(&json!({}), Some(0))).await, 2, 0);
        }

        #[tokio::test]
        async fn a_result_stored_before_the_limit_stays_and_the_one_over_it_is_not_stored() {
            let tool = GivesInTurn(vec![json!({ "words": "small" }), json!({ "words": "<a".repeat(1000) })], Some(4000));
            let chatted = chat_on(tool, Reply::calls([("gives", json!({})), ("gives", json!({}))])).await;
            assert_over_limit(&chatted, 4012, 4000);
            assert_eq!(chatted.stored, ["{\"words\":\"small\"}"], "the first call's result is true and was stored");
            assert_eq!(chatted.endings, [false, true]);
        }

        /// The class is read off the cause's type, so no caller can land in it: not a database down, and not a cause that copies the limit's words exactly.
        #[tokio::test]
        async fn a_tool_that_broke_stays_our_setup_even_in_the_limits_own_words() {
            for cause in ["the database is down", "`gives` answered 4012 bytes, more than its limit of 4000"] {
                let chatted = chat(Breaks(cause)).await;
                let Err(ended) = &chatted.ended else { panic!("the chat must end unanswered") };
                let ChatReason::ToolFailed(failed) = &ended.reason else { panic!("the chat must end ToolFailed") };
                assert_eq!(failed.source().unwrap().to_string(), cause);
                assert_eq!(ended.trouble(), Trouble::OurSetup, "{cause}");
                assert!(chatted.stored.is_empty());
                assert_eq!(chatted.endings, [true]);
            }
        }
    }

    fn user() -> Turn {
        Turn::User { text: "opening".to_owned() }
    }

    fn calls(ids: &[&str]) -> Turn {
        Turn::Assistant { text: String::new(), calls: ids.iter().map(|id| Called { id: (*id).to_owned(), name: "t".to_owned(), arguments: "{}".to_owned() }).collect(), by: "m".to_owned() }
    }

    fn result(id: &str) -> Turn {
        Turn::ToolResult { call_id: id.to_owned(), text: "ok".to_owned() }
    }

    fn answer() -> Turn {
        Turn::Assistant { text: "{}".to_owned(), calls: Vec::new(), by: "m".to_owned() }
    }

    #[test]
    fn the_rows_say_what_comes_next() {
        assert!(matches!(parse(&[user()]).unwrap().position, Position::Ask));
        let run = parse(&[user(), calls(&["a", "b"]), result("a")]).unwrap();
        let Position::Run(pending) = run.position else { panic!("the second call has no result") };
        assert_eq!(pending.iter().map(|p| p.call_number).collect::<Vec<_>>(), [1]);
        assert!(matches!(parse(&[user(), calls(&["a"]), result("a")]).unwrap().position, Position::Ask));
        let second_round = parse(&[user(), calls(&["a"]), result("a"), calls(&["b"])]).unwrap();
        let Position::Run(pending) = second_round.position else { panic!("the second round's call has no result") };
        assert_eq!((pending[0].call_number, second_round.replies), (1, 2), "call numbers run across replies, from 0");
        assert!(matches!(parse(&[user(), answer()]).unwrap().position, Position::Finished { .. }));
    }

    #[test]
    fn rows_out_of_order_are_nobodys_to_guess_from() {
        assert!(parse(&[]).is_none(), "no opening");
        assert!(parse(&[answer()]).is_none(), "an answer is not an opening");
        assert!(parse(&[user(), answer(), user()]).is_none(), "rows after the final answer");
        assert!(parse(&[user(), calls(&["a"]), result("zzz")]).is_none(), "a result for a call that was not made");
        assert!(parse(&[user(), calls(&["a", "b"]), result("b")]).is_none(), "results out of the reply's order");
        assert!(parse(&[user(), calls(&["a"]), answer()]).is_none(), "a reply where a result belongs");
    }

    /// The stored shape of a row is a wire shape: a history written today must be readable by the next build. A real row, as the caller keeps it.
    #[test]
    fn a_stored_row_reads_back_as_it_was_written() {
        let stored = r#"{"role":"assistant","text":"","calls":[{"id":"call_0","name":"echo","arguments":"{\"text\":\"hi\"}"}],"by":"openai/gpt-6-luna"}"#;
        let Ok(Message(Turn::Assistant { calls, by, .. })) = serde_json::from_str::<Message>(stored) else { panic!("a stored row did not read back") };
        assert_eq!((calls[0].name.as_str(), by.as_str()), ("echo", "openai/gpt-6-luna"));
        let answer = r#"{"role":"assistant","text":"{}","by":"m"}"#;
        assert!(matches!(serde_json::from_str::<Message>(answer), Ok(Message(Turn::Assistant { .. }))), "a final answer has no `calls` key");
        let written = serde_json::to_string(&Message(answer_turn())).unwrap();
        assert!(!written.contains("calls"), "a final answer writes no empty `calls`: {written}");
    }

    fn answer_turn() -> Turn {
        answer()
    }

    /// At 40,000 bytes and 2,000 output tokens, the current all-route reservation envelope is $0.01 per attempt,
    /// hence $0.12 for six requests with one possible repair each. This is a hold ceiling, not the expected bill.
    #[test]
    fn what_a_chat_can_hold_is_every_request_twice_at_the_largest_history() {
        static AGENT: ChatPrompt<(), ()> = Prompt::new("cost", "x", &[crate::models::LUNA], 2_000).with_chat(ChatOptions { max_requests: 6, largest_history: 40_000 });
        assert_eq!(AGENT.max_cost(), Usd::from_micro_usd(120_000).unwrap());
        assert_eq!(AGENT.longest_call(), Prompt::<(), ()>::new("x", "x", &[crate::models::LUNA], 1).longest_call() * 6);
    }
}
