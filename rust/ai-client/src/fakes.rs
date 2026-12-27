//! Scripted vendors for the contract tests (feature `fakes`, a dev-dependency feature only). They replace the network and nothing else: the real list, the real
//! windows, the real hold sizing and the real classification of endings all run over them.
//!
//! A test scripts a JOB by its const, never by a private name string: `Script::new().on(&EXTRACT, [Reply::answer(..), Reply::Throttled])`. Each job has a queue of replies and
//! step k goes to the k-th request asked of it, whichever model that is, so a test still reads `answered_by`. A job asked in parallel is scripted by a function of its
//! input as JSON (`on_input`), which never depends on the order callers arrive in. A job nobody scripted, or one whose queue is empty, is a test failure (a panic that
//! names it), never a default reply. A reply a job cannot show (a `Cut` for `embed`) is refused when the script is written.
//!
//! The vendor bodies are not part of what a test sees: `Recorded::inputs` is what the model was asked, as the caller's JSON, and ai-client's own tests keep the
//! byte-for-byte checks of the request inside this crate.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use async_trait::async_trait;
use budget::{CallCost, Hold, MeteredFailure, MeteredReply, MissFactor, PaidRef, Spend, Split, Usd};
use clock::Clock;
use http_body_util::BodyExt;
use serde::Serialize;
use serde_json::{json, Value};

use crate::answer::{Answered, Unanswered};
use crate::chat::{ChatPrompt, History, HistoryFailed, Message};
use crate::check::{Check, Choices};
use crate::client::AiClient;
use crate::http::{AuthedHttp, Http, NoReply};
use crate::models::{Embedding, Model, Vendor, LUNA};
use crate::money::Bill;
use crate::prompt::Prompt;
use crate::transcribe::{Transcriber, Transcript};
use crate::vendor::{AudioBody, Called, Decider, EmbedCall, EmbedReply, Embedder, Finish, Hearer, JevCall, JevReply, RawPick, RequestFailed, TranscribeReply, Usage, WriteCall, WriteReply, Writer};
use crate::{assemblyai, openrouter, typesafe};

/// What one scripted request does: one list of faults for every vendor, and the answers a job can be given, made with `Reply::answer`, `Reply::calls`, `Reply::pick`,
/// `Reply::vectors` and `Reply::heard` so that an answer is the job's own type and never a hand-written `json!`.
#[derive(Debug, Clone)]
pub enum Reply {
    /// The model declined: the wrapper's `declined` arm.
    Declined,
    /// The vendor's own typed refusal field is set and the content is empty.
    Refused,
    /// Cut at `max_tokens`: with a partial answer, or with empty content when `partial` is false.
    Cut { partial: bool },
    /// A 200 that is not the shape the vendor promised.
    Garbled,
    /// An attempt that is already past its give-up, so a test runs at full speed.
    Hang,
    /// The reply `then` arrives only after `after` of the runtime's time (a test pauses it), so the give-up in force decides whether it is read or the attempt is cut.
    /// Make one with `Reply::slow`.
    Slow { after: Duration, then: Box<Reply> },
    /// A 429.
    Throttled,
    /// A 401.
    KeyRefused,
    /// A 402: the vendor's own account is empty.
    OutOfCredit,
    /// A 404.
    ModelGone,
    /// A reply that names another model than the one asked.
    WrongModel,
    /// A 503.
    Down,
    /// A transcription job the vendor ended as `error`: documented as not billed, so it is recorded as free.
    JobFailed,
    /// An answer, made by one of the constructors below.
    Made(Made),
}

/// What a constructor of `Reply` made. No public constructor of its own, so a test cannot write an untyped answer by hand.
#[derive(Debug, Clone)]
pub struct Made(Payload);

#[derive(Debug, Clone)]
enum Payload {
    Answer(Value),
    Calls(Vec<(String, Value)>),
    Pick { probabilities: Vec<(&'static str, f64)>, confidence: f64 },
    Vectors(Vec<Vec<f32>>),
    /// A rule about meaning, not one reply: it stays at the front of the queue for every call after it.
    VectorsBy(fn(&str) -> Vec<f32>),
    Heard(Transcript),
}

impl Reply {
    /// A reply whose answer arm is `answer`, typed as the prompt's own output.
    pub fn answer<T: Serialize>(answer: T) -> Reply {
        match serde_json::to_value(answer) {
            Ok(value) => Reply::Made(Made(Payload::Answer(value))),
            Err(why) => panic!("Reply::answer: the answer cannot be written as JSON: {why}"),
        }
    }

    /// A chat reply that calls tools: each is a tool's name and the arguments the model wrote. The fake numbers the vendor's call ids itself, so a test never sees one.
    pub fn calls<'a>(calls: impl IntoIterator<Item = (&'a str, Value)>) -> Reply {
        Reply::Made(Made(Payload::Calls(calls.into_iter().map(|(name, arguments)| (name.to_owned(), arguments)).collect())))
    }

    /// Jev picks `choice` with this probability; the other options share the rest, so `confidence` (the gap to the runner-up) is whatever that makes it.
    pub fn pick<C: Choices>(choice: C, probability: f64) -> Reply {
        let others = C::OPTIONS.iter().filter(|option| option.key() != choice.key()).count().max(1) as f64;
        let rest = (1.0 - probability) / others;
        let probabilities = C::OPTIONS.iter().map(|option| (option.key(), if option.key() == choice.key() { probability } else { rest })).collect();
        Reply::Made(Made(Payload::Pick { probabilities, confidence: (probability - rest).max(0.0) }))
    }

    /// One vector per text asked, in order. The count is the script's to get right: a different count is the verb's `Unreadable`.
    pub fn vectors(rows: Vec<Vec<f32>>) -> Reply {
        Reply::Made(Made(Payload::Vectors(rows)))
    }

    /// Every text asked is embedded with `meaning`, so a test states what "near" means (which words share an axis) and not the order the texts arrive in. It answers
    /// every call after it too.
    pub fn vectors_by(meaning: fn(&str) -> Vec<f32>) -> Reply {
        Reply::Made(Made(Payload::VectorsBy(meaning)))
    }

    /// A finished transcription, run by the first model on the transcriber's list.
    pub fn heard(transcript: Transcript) -> Reply {
        Reply::Made(Made(Payload::Heard(transcript)))
    }

    /// `then`, delivered after `after`.
    pub fn slow(after: Duration, then: Reply) -> Reply {
        assert!(!matches!(then, Reply::Slow { .. }), "Reply::slow: a slow reply is delayed once");
        Reply::Slow { after, then: Box::new(then) }
    }
}

/// The kinds of job, which decide what a reply can be.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Prompt,
    Chat,
    Check,
    Embed,
    Hear,
}

impl Reply {
    /// Can this reply be shown by a job of this kind? A reply a job cannot show would be an answer nobody asked for, so the script refuses it when it is written.
    fn fits(&self, kind: Kind) -> bool {
        use Kind::{Chat, Check, Embed, Hear, Prompt};
        match self {
            Reply::Declined | Reply::Refused | Reply::Cut { .. } => matches!(kind, Prompt | Chat),
            Reply::Garbled | Reply::Hang | Reply::Throttled | Reply::KeyRefused | Reply::ModelGone | Reply::WrongModel => true,
            Reply::Slow { then, .. } => then.fits(kind),
            Reply::OutOfCredit => matches!(kind, Prompt | Chat | Embed),
            Reply::Down => matches!(kind, Prompt | Chat | Check),
            Reply::JobFailed => kind == Hear,
            Reply::Made(Made(payload)) => match payload {
                Payload::Answer(_) => matches!(kind, Prompt | Chat | Check),
                Payload::Calls(_) => kind == Chat,
                Payload::Pick { .. } => kind == Check,
                Payload::Vectors(_) | Payload::VectorsBy(_) => kind == Embed,
                Payload::Heard(_) => kind == Hear,
            },
        }
    }
}

/// A job a script can be written for: the const the owner of the text wrote. Implemented for the job consts only.
pub trait Scripted {
    #[doc(hidden)]
    fn scripted(&self) -> Slot;
}

/// Which job, as the script knows it.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Slot(SlotKind);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum SlotKind {
    Prompt(&'static str),
    Chat(&'static str),
    Check(&'static str),
    Embed,
    Hear,
}

impl Slot {
    fn kind(self) -> Kind {
        match self.0 {
            SlotKind::Prompt(_) => Kind::Prompt,
            SlotKind::Chat(_) => Kind::Chat,
            SlotKind::Check(_) => Kind::Check,
            SlotKind::Embed => Kind::Embed,
            SlotKind::Hear => Kind::Hear,
        }
    }
}

impl<I, O> Scripted for Prompt<I, O> {
    fn scripted(&self) -> Slot {
        Slot(SlotKind::Prompt(self.name()))
    }
}

impl<I, O> Scripted for ChatPrompt<I, O> {
    fn scripted(&self) -> Slot {
        Slot(SlotKind::Chat(self.prompt.name()))
    }
}

impl<I: 'static, C: 'static> Scripted for Check<I, C> {
    fn scripted(&self) -> Slot {
        Slot(SlotKind::Check(self.name()))
    }
}

impl Scripted for Embedding {
    fn scripted(&self) -> Slot {
        Slot(SlotKind::Embed)
    }
}

impl Scripted for Transcriber {
    fn scripted(&self) -> Slot {
        Slot(SlotKind::Hear)
    }
}

/// A job whose input is JSON a function can read: a prompt and a check. A chat has no one input, and a recording or an embedding has none a test would write a rule over.
pub trait ScriptedByInput: Scripted {}
impl<I, O> ScriptedByInput for Prompt<I, O> {}
impl<I: 'static, C: 'static> ScriptedByInput for Check<I, C> {}

enum Rule {
    /// The next reply, taken as requests arrive.
    Queue(VecDeque<Reply>),
    /// A reply worked out from the input as JSON: the same input always gets the same reply, whichever order callers arrive in.
    By(fn(&Value) -> Reply),
}

/// What a script was asked, kept for the test to read: `Recorded::inputs` and `Recorded::bodies`.
#[derive(Clone, Default)]
pub struct Recorded(Arc<Mutex<Log>>);

#[derive(Default)]
struct Log {
    inputs: Vec<(Key, Value)>,
    bodies: Vec<Value>,
}

/// What an input is filed under: the name of the prompt or check that was asked, or the one embedding job.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Key {
    Named(String),
    Embed,
}

impl Slot {
    fn key(self) -> Option<Key> {
        match self.0 {
            SlotKind::Prompt(name) | SlotKind::Check(name) => Some(Key::Named(name.to_owned())),
            SlotKind::Embed => Some(Key::Embed),
            // A chat has no one input, and a recording's is audio.
            SlotKind::Chat(_) | SlotKind::Hear => None,
        }
    }
}

impl Recorded {
    /// What the model was asked under this job, in order, as the caller's JSON: every paid request, a repair ask included (it asks the same question again).
    pub fn inputs<J: Scripted>(&self, job: &J) -> Vec<Value> {
        let Some(key) = job.scripted().key() else { return Vec::new() };
        self.0.lock().unwrap_or_else(PoisonError::into_inner).inputs.iter().filter(|(asked, _)| *asked == key).map(|(_, input)| input.clone()).collect()
    }

    /// Every request body sent to the writing vendor, in order, as JSON: what the model was shown, down to the tools offered and whether it may call them.
    pub fn bodies(&self) -> Vec<Value> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).bodies.clone()
    }

    fn input(&self, key: Key, input: Value) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).inputs.push((key, input));
    }

    fn body(&self, body: Value) {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).bodies.push(body);
    }
}

/// The script for a scripted client: a queue of replies per job, or a rule over the input.
#[derive(Default)]
pub struct Script {
    rules: Vec<(Slot, Rule)>,
    recorded: Option<Recorded>,
}

impl Script {
    pub fn new() -> Script {
        Script::default()
    }

    /// The replies for `job`, taken in order as it is asked. A job is scripted once: two answers for one job and nothing says which is meant.
    pub fn on<J: Scripted>(mut self, job: &J, replies: impl IntoIterator<Item = Reply>) -> Script {
        let slot = job.scripted();
        let replies: VecDeque<Reply> = replies.into_iter().collect();
        for reply in &replies {
            assert!(reply.fits(slot.kind()), "scripted client: {reply:?} is a reply that a {:?} job cannot show", slot.kind());
        }
        self.rules.push((slot, Rule::Queue(replies)));
        self
    }

    /// The reply for `job` worked out from the input it is asked as JSON, for the same job asked in parallel. The function holds no state, so it cannot make a reply depend on
    /// the order callers arrive in, which is the thing a script by input exists to remove.
    pub fn on_input<J: ScriptedByInput>(mut self, job: &J, by: fn(&Value) -> Reply) -> Script {
        self.rules.push((job.scripted(), Rule::By(by)));
        self
    }

    /// Keeps what the client is asked, for the test to read.
    pub fn recording(mut self) -> (Script, Recorded) {
        let recorded = Recorded::default();
        self.recorded = Some(recorded.clone());
        (self, recorded)
    }
}

impl AiClient {
    /// A client over the scripted vendors. A job scripted twice is refused here, before any call runs.
    pub fn scripted(script: Script, clock: Clock) -> AiClient {
        let Script { rules, recorded } = script;
        let mut writers: HashMap<&'static str, (Kind, Mutex<Rule>)> = HashMap::new();
        let mut checks: HashMap<&'static str, Mutex<Rule>> = HashMap::new();
        let (mut embedder, mut hearer) = (None, None);
        for (slot, rule) in rules {
            let twice = |what: &str| panic!("scripted client: the {what} is scripted twice; one job answers one way");
            match slot.0 {
                SlotKind::Prompt(name) | SlotKind::Chat(name) => {
                    if writers.insert(name, (slot.kind(), Mutex::new(rule))).is_some() {
                        twice(&format!("prompt `{name}`"));
                    }
                }
                SlotKind::Check(name) => {
                    if checks.insert(name, Mutex::new(rule)).is_some() {
                        twice(&format!("check `{name}`"));
                    }
                }
                SlotKind::Embed => {
                    if embedder.replace(rule).is_some() {
                        twice("embedding job");
                    }
                }
                SlotKind::Hear => {
                    if hearer.replace(rule).is_some() {
                        twice("transcriber");
                    }
                }
            }
        }
        let queue = |rule: Option<Rule>| match rule {
            Some(Rule::Queue(replies)) => replies,
            Some(Rule::By(_)) => panic!("scripted client: a script by input is for a prompt or a check"),
            None => VecDeque::new(),
        };
        AiClient::from_vendors(
            Arc::new(ScriptedWriter { rules: writers, recorded: recorded.clone() }),
            Arc::new(ScriptedEmbedder { queue: Mutex::new(queue(embedder)), recorded: recorded.clone() }),
            Arc::new(ScriptedDecider { rules: checks, recorded: recorded.clone() }),
            Arc::new(ScriptedHearer { setup: OnceLock::new(), queue: Mutex::new(queue(hearer)) }),
            clock,
        )
    }
}

/// A fixed small stated bill per scripted reply, so every reply that arrives books a row.
fn bill() -> Bill {
    match Usd::from_micro_usd(100) {
        Ok(usd) => Bill::stated(usd),
        Err(_) => Bill::unknown(),
    }
}

/// Jev emits a single classification token and holds only input tokens (~1–20 micro-USD),
/// so a scripted Jev reply bills 1 micro-USD instead of `bill()`'s flat 100 micro-USD, which
/// would artificially overrun a tight nested cap.
fn jev_bill() -> Bill {
    match Usd::from_micro_usd(1) {
        Ok(usd) => Bill::listed(usd),
        Err(_) => Bill::unknown(),
    }
}

/// What every scripted reply says it counted. Small and fixed, so a test can tell it from the hold's basis.
const SCRIPTED_USAGE: Usage = Usage { input_tokens: 120, output_tokens: 30 };

/// The next reply for a job: from its queue, or worked out from the input. A job nobody scripted and a queue that ran dry are test failures that name the job.
fn next(rule: &Mutex<Rule>, what: &str, input: Option<&Value>) -> Reply {
    let mut rule = rule.lock().unwrap_or_else(PoisonError::into_inner);
    match &mut *rule {
        Rule::Queue(queue) => queue.pop_front().unwrap_or_else(|| panic!("scripted client: no reply is left for {what}")),
        Rule::By(by) => match input {
            Some(input) => by(input),
            None => panic!("scripted client: {what} is scripted by its input, and this request has none"),
        },
    }
}

fn status(code: u16) -> RequestFailed {
    openrouter::failed(openrouter::Fault::Status { code, limit_source: None, routed: false })
}

struct ScriptedWriter {
    rules: HashMap<&'static str, (Kind, Mutex<Rule>)>,
    recorded: Option<Recorded>,
}

#[async_trait]
impl Writer for ScriptedWriter {
    fn vendor_for(&self, _model: &Model) -> Vendor {
        Vendor::OpenRouter
    }

    fn ready_for(&self, _model: &Model) -> Result<(), crate::answer::OurSide> {
        Ok(())
    }

    fn encode(&self, call: &WriteCall) -> Result<Vec<u8>, crate::answer::OurSide> {
        openrouter::encode(call)
    }

    async fn send(&self, _model: Model, body: Vec<u8>, input: Option<Arc<Value>>) -> Result<WriteReply, RequestFailed> {
        let Ok(request) = serde_json::from_slice::<Value>(&body) else { panic!("scripted writer: the request is not JSON") };
        let Some(slug) = request.get("model").and_then(Value::as_str).map(str::to_owned) else { panic!("scripted writer: the request names no model") };
        // The name `encode` wrote into `response_format`, which is the vendor's own field for it.
        let Some(name) = request.pointer("/response_format/json_schema/name").and_then(Value::as_str) else { panic!("scripted writer: the request names no prompt") };
        if let Some(recorded) = &self.recorded {
            recorded.body(request.clone());
            if let Some(input) = &input {
                recorded.input(Key::Named(name.to_owned()), (**input).clone());
            }
        }
        let Some((_, rule)) = self.rules.get(name) else { panic!("scripted client: nothing is scripted for the prompt `{name}`") };
        let reply = next(rule, &format!("the prompt `{name}`"), input.as_deref());
        play(reply, &slug).await
    }
}

/// What one scripted writing request does.
async fn play(reply: Reply, slug: &str) -> Result<WriteReply, RequestFailed> {
    let reply = match reply {
        Reply::Slow { after, then } => {
            tokio::time::sleep(after).await;
            *then
        }
        other => other,
    };
    let wrote = |content: String, finish: Finish, refused: bool, served_as: &str| WriteReply {
        served_as: Some(served_as.to_owned()),
        content,
        finish,
        vendor_refused: refused,
        cost: bill(),
        usage: Some(SCRIPTED_USAGE),
        calls: Vec::new(),
    };
    match reply {
        Reply::Made(Made(Payload::Answer(answer))) => Ok(wrote(json!({ "answer": answer }).to_string(), Finish::Stop, false, slug)),
        Reply::Made(Made(Payload::Calls(calls))) => {
            let calls = calls.into_iter().enumerate().map(|(at, (name, arguments))| Called { id: format!("call_{at}"), name, arguments: arguments.to_string() }).collect();
            Ok(WriteReply { calls, ..wrote(String::new(), Finish::Other, false, slug) })
        }
        Reply::Declined => Ok(wrote(json!({ "declined": { "reason": "scripted" } }).to_string(), Finish::Stop, false, slug)),
        Reply::Refused => Ok(wrote(String::new(), Finish::Stop, true, slug)),
        Reply::Cut { partial: true } => Ok(wrote("{\"answer\":{\"cut".to_owned(), Finish::Length, false, slug)),
        Reply::Cut { partial: false } => Ok(wrote(String::new(), Finish::Length, false, slug)),
        Reply::Garbled => Ok(wrote("not the wrapper".to_owned(), Finish::Stop, false, slug)),
        Reply::WrongModel => Ok(wrote(json!({ "answer": {} }).to_string(), Finish::Stop, false, "scripted/other-model")),
        Reply::Hang => Err(openrouter::failed(openrouter::Fault::NoReply(NoReply::Hung))),
        Reply::Throttled => Err(status(429)),
        Reply::KeyRefused => Err(status(401)),
        Reply::OutOfCredit => Err(status(402)),
        Reply::ModelGone => Err(status(404)),
        Reply::Down => Err(status(503)),
        other @ (Reply::JobFailed | Reply::Slow { .. } | Reply::Made(_)) => panic!("scripted writer: {other:?} is not a reply a writing job can show"),
    }
}

struct ScriptedEmbedder {
    queue: Mutex<VecDeque<Reply>>,
    recorded: Option<Recorded>,
}

#[async_trait]
impl Embedder for ScriptedEmbedder {
    fn vendor_for(&self, _model: &Model) -> Vendor {
        Vendor::OpenRouter
    }

    fn ready_for(&self, _model: &Model) -> Result<(), crate::answer::OurSide> {
        Ok(())
    }

    fn encode(&self, call: &EmbedCall) -> Result<Vec<u8>, crate::answer::OurSide> {
        openrouter::encode_embed(call)
    }

    async fn send(&self, _model: Model, body: Vec<u8>) -> Result<EmbedReply, RequestFailed> {
        let texts: Option<Vec<String>> = match serde_json::from_slice::<Value>(&body) {
            Ok(request) => request.get("input").and_then(Value::as_array).map(|inputs| inputs.iter().filter_map(|text| text.as_str().map(str::to_owned)).collect()),
            Err(_) => None,
        };
        let Some(texts) = texts else { panic!("scripted embedder: the request names no input") };
        if let Some(recorded) = &self.recorded {
            recorded.input(Key::Embed, json!(texts));
        }
        // A rule about meaning stays at the front for every call after it.
        let step = {
            let mut queue = self.queue.lock().unwrap_or_else(PoisonError::into_inner);
            match queue.front() {
                Some(Reply::Made(Made(Payload::VectorsBy(meaning)))) => Some(Reply::vectors_by(*meaning)),
                _ => queue.pop_front(),
            }
        };
        let Some(step) = step else { panic!("scripted client: no reply is left for the embedding job") };
        let reply = |vectors: Vec<Vec<f32>>, served_as: &str| -> Result<EmbedReply, RequestFailed> {
            // The reply goes through the real reader, so a scripted vector is decoded exactly as a vendor's is.
            let data: Vec<Value> = vectors.iter().enumerate().map(|(index, vector)| json!({ "index": index, "embedding": vector })).collect();
            let wire = json!({ "model": served_as, "data": data, "usage": { "prompt_tokens": 12, "total_tokens": 12, "cost": 0.0000002 } });
            openrouter::read_embed_reply(wire.to_string().as_bytes()).map_err(openrouter::failed)
        };
        // The name a real reply carries (tests/recorded/openrouter-embed-text-embedding-3-small-200.json), not the slug sent.
        let slug = "text-embedding-3-small";
        match step {
            Reply::Made(Made(Payload::Vectors(vectors))) => reply(vectors, slug),
            Reply::Made(Made(Payload::VectorsBy(meaning))) => reply(texts.iter().map(|text| meaning(text)).collect(), slug),
            Reply::WrongModel => reply(vec![vec![0.5; 3]; texts.len()], "scripted/other-model"),
            Reply::Garbled => Err(openrouter::failed(openrouter::Fault::Garbled)),
            Reply::Hang => Err(openrouter::failed(openrouter::Fault::NoReply(NoReply::Hung))),
            Reply::Throttled => Err(status(429)),
            Reply::KeyRefused => Err(status(401)),
            Reply::OutOfCredit => Err(status(402)),
            Reply::ModelGone => Err(status(404)),
            other => panic!("scripted embedder: {other:?} is not a reply an embedding job can show"),
        }
    }
}

struct ScriptedDecider {
    rules: HashMap<&'static str, Mutex<Rule>>,
    recorded: Option<Recorded>,
}

#[async_trait]
impl Decider for ScriptedDecider {
    fn ready(&self) -> Result<(), crate::answer::OurSide> {
        Ok(())
    }

    fn encode(&self, call: &JevCall) -> Result<Vec<u8>, crate::answer::OurSide> {
        typesafe::encode(call)
    }

    async fn send(&self, check: &'static str, body: Vec<u8>) -> Result<JevReply, RequestFailed> {
        let Ok(request) = serde_json::from_slice::<Value>(&body) else { panic!("scripted typesafe: the request is not JSON") };
        let Some(state) = request.get("state") else { panic!("scripted typesafe: the request holds no state") };
        let Some(criteria) = request
            .get("questions")
            .and_then(|questions| questions.get(typesafe::QUESTION))
            .and_then(|question| question.get("criteria"))
            .and_then(Value::as_object)
        else {
            panic!("scripted typesafe: the request holds no criteria for `{check}`");
        };
        let options: Vec<String> = criteria.keys().cloned().collect();
        if let Some(recorded) = &self.recorded {
            recorded.input(Key::Named(check.to_owned()), state.clone());
        }
        let Some(rule) = self.rules.get(check) else { panic!("scripted client: nothing is scripted for the check `{check}`") };
        play_jev(check, &options, next(rule, &format!("the check `{check}`"), Some(state))).await
    }
}

/// What one scripted Jev request does.
async fn play_jev(check: &'static str, options: &[String], reply: Reply) -> Result<JevReply, RequestFailed> {
    let status = |code: u16| Err(typesafe::failed(typesafe::Fault::Status { code, error_type: None }));
    let reply = match reply {
        Reply::Slow { after, then } => {
            if matches!(*then, Reply::Declined | Reply::Refused | Reply::Cut { .. } | Reply::OutOfCredit) {
                return status(503);
            }
            tokio::time::sleep(after).await;
            *then
        }
        other => other,
    };
    match reply {
        Reply::Made(Made(Payload::Pick { probabilities, confidence })) => {
            let mut best: Option<(&'static str, f64)> = None;
            for (key, p) in &probabilities {
                if best.is_none_or(|(_, top)| *p > top) {
                    best = Some((key, *p));
                }
            }
            let Some((choice, _)) = best else { panic!("scripted typesafe: a pick with no probabilities") };
            Ok(JevReply {
                served_as: Some(crate::models::JEV_1_13.slug().to_owned()),
                pick: Some(RawPick {
                    choice: choice.to_owned(),
                    probabilities: probabilities.iter().map(|(k, p)| ((*k).to_owned(), *p)).collect(),
                    confidence: Some(confidence),
                }),
                cost: jev_bill(),
            })
        }
        Reply::Made(Made(Payload::Answer(Value::String(choice)))) => {
            if !options.iter().any(|option| option == &choice) {
                panic!("scripted typesafe: `{choice}` is not one of the options for `{check}` ({options:?})");
            }
            let probability = 0.99;
            let others = options.len().saturating_sub(1).max(1) as f64;
            let rest = (1.0 - probability) / others;
            let probabilities = options
                .iter()
                .map(|option| (option.clone(), if option == &choice { probability } else { rest }))
                .collect();
            Ok(JevReply {
                served_as: Some(crate::models::JEV_1_13.slug().to_owned()),
                pick: Some(RawPick {
                    choice,
                    probabilities,
                    confidence: Some((probability - rest).max(0.0)),
                }),
                cost: jev_bill(),
            })
        }
        Reply::Declined | Reply::Refused | Reply::Cut { .. } | Reply::OutOfCredit => status(503),
        Reply::WrongModel => Ok(JevReply { served_as: Some("jev-other".to_owned()), pick: None, cost: jev_bill() }),
        Reply::Garbled => Err(typesafe::failed(typesafe::Fault::Garbled)),
        Reply::Hang => Err(typesafe::failed(typesafe::Fault::NoReply(NoReply::Hung))),
        Reply::Down => status(503),
        Reply::ModelGone => status(404),
        Reply::Throttled => status(429),
        Reply::KeyRefused => status(401),
        other => panic!("scripted typesafe: {other:?} is not a reply a check can show"),
    }
}

struct ScriptedHearer {
    /// Built on the first transcription and kept for this fake alone: a scripted client that never transcribes never pays for two web clients.
    setup: OnceLock<Result<AuthedHttp, crate::answer::OurSide>>,
    queue: Mutex<VecDeque<Reply>>,
}

#[async_trait]
impl Hearer for ScriptedHearer {
    fn ready(&self) -> Result<AuthedHttp, crate::answer::OurSide> {
        // The real client-building path with a made-up key: nothing here ever sends, so the key is never used.
        match self.setup.get_or_init(|| assemblyai::authed(Some("scripted"), Http::build(), Http::build_upload())) {
            Ok(http) => Ok(http.clone()),
            Err(why) => Err(*why),
        }
    }

    async fn send(&self, _http: AuthedHttp, models: &'static [Model], audio: AudioBody, _at_most: Duration) -> Result<TranscribeReply, RequestFailed> {
        // The audio body is always read to its end first, as the real upload reads it, so a body that fails takes the same road to `OnOurSide` as it does in production.
        if audio.collect().await.is_err() {
            return Err(assemblyai::failed(assemblyai::Fault::BodyFailed));
        }
        let step = self.queue.lock().unwrap_or_else(PoisonError::into_inner).pop_front();
        let Some(step) = step else { panic!("scripted client: no reply is left for the transcriber") };
        match step {
            Reply::Made(Made(Payload::Heard(transcript))) => Ok(TranscribeReply { served_by: models.first().copied(), transcript, cost: bill() }),
            // A model that is not on the list ran the job.
            Reply::WrongModel => Ok(TranscribeReply { served_by: None, transcript: Transcript { text: "scripted".to_owned(), language: None, segments: Vec::new(), audio_duration: None }, cost: bill() }),
            Reply::Garbled => Err(assemblyai::failed(assemblyai::Fault::Garbled)),
            Reply::Hang => Err(assemblyai::failed(assemblyai::Fault::NoReply(NoReply::Hung))),
            Reply::Throttled => Err(assemblyai::failed(assemblyai::Fault::Status { code: 429 })),
            Reply::KeyRefused => Err(assemblyai::failed(assemblyai::Fault::Status { code: 401 })),
            Reply::JobFailed => Err(assemblyai::failed(assemblyai::Fault::JobFailed)),
            other => panic!("scripted hearer: {other:?} is not a reply a transcriber can show"),
        }
    }
}

// ---------------------------------------------------------------------------------------------------------------------------------
// Endings made with real receipts
// ---------------------------------------------------------------------------------------------------------------------------------

/// `paid` real rows on the test's own ledger. Only budget makes a `PaidRef`, so a test that needs an ending carrying receipts gets them from here and not from a
/// constructor, which does not exist.
async fn mint(spend: &Spend, paid: usize) -> Vec<PaidRef> {
    let Ok(one) = Usd::from_micro_usd(1) else { panic!("a micro-dollar is a sum") };
    let mut rows = Vec::with_capacity(paid);
    for _ in 0..paid {
        let Ok(hold) = Hold::split(Split { estimated: one, enforced: Usd::ZERO, miss: MissFactor::from_per_mille(0) }) else { panic!("one micro-dollar is a hold") };
        let booked = spend.pay(hold, move || async move { Ok::<_, MeteredFailure<()>>(MeteredReply::new((), CallCost::stated(one))) }).await;
        match booked {
            Ok(billed) => rows.push(billed.paid_ref),
            Err(_) => panic!("fakes: the test's ledger would not book a row"),
        }
    }
    rows
}

static ENDING: Prompt<(), Value> = Prompt::new("fakes-ending", "Say anything.", &[LUNA], 100);

/// An `Unanswered` that ends the way `fault` ends a call, carrying `paid` real receipts. The ending is the real engine's: a call to one scripted model is made and ends as
/// that fault ends it, so a test never holds a reason it could not have got. A fault that stops the list pays once and a garbled reply pays twice (the repair ask), so
/// the engine's own receipts come first and further real rows are booked up to `paid`; more than `paid` are dropped.
pub async fn ended(spend: &Spend, fault: Reply, paid: usize) -> Unanswered {
    assert!(fault.fits(Kind::Prompt), "fakes::ended: {fault:?} is not a fault a writing call can end in");
    let script = Script::new().on(&ENDING, [fault.clone(), fault]);
    let ai = AiClient::scripted(script, Clock::real());
    let Err(mut ended) = ai.json(&ENDING, &(), spend).await else { panic!("fakes::ended: the fault did not end the call") };
    if ended.receipts.len() < paid {
        let more = mint(spend, paid - ended.receipts.len()).await;
        ended.receipts.extend(more);
    }
    ended.receipts.truncate(paid);
    ended
}

/// An `Answered` carrying `paid` real receipts, answered by `by`.
pub async fn answered<T>(spend: &Spend, answer: T, by: Model, paid: usize) -> Answered<T> {
    Answered::new(answer, by, mint(spend, paid).await)
}

// ---------------------------------------------------------------------------------------------------------------------------------
// A conversation held in memory
// ---------------------------------------------------------------------------------------------------------------------------------

/// A conversation held in memory: the table a chat test hands to `AiClient::chat`. `crashing_at(n)` makes every append from index `n` on fail with `StoreBroke`, which
/// is how a test kills a run between two rows with one named call (a `Message` has no public constructor, so a test cannot prefill a crash by hand); `restart()` lets
/// appends work again with the rows written so far kept.
#[derive(Default)]
pub struct InMemoryHistory {
    state: Mutex<HistoryState>,
}

#[derive(Default)]
struct HistoryState {
    rows: Vec<Message>,
    crash_from: Option<usize>,
}

#[derive(Debug)]
struct Crashed;

impl std::fmt::Display for Crashed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the scripted history crashed")
    }
}

impl std::error::Error for Crashed {}

impl InMemoryHistory {
    pub fn new() -> InMemoryHistory {
        InMemoryHistory::default()
    }

    pub fn crashing_at(self, index: usize) -> InMemoryHistory {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).crash_from = Some(index);
        self
    }

    pub fn restart(&self) {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).crash_from = None;
    }

    /// How many rows are written.
    pub fn len(&self) -> usize {
        self.state.lock().unwrap_or_else(PoisonError::into_inner).rows.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl History for InMemoryHistory {
    async fn load(&self) -> Result<Vec<Message>, HistoryFailed> {
        Ok(self.state.lock().unwrap_or_else(PoisonError::into_inner).rows.clone())
    }

    async fn append(&self, index: usize, message: &Message) -> Result<(), HistoryFailed> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.crash_from.is_some_and(|from| index >= from) {
            return Err(HistoryFailed::StoreBroke(Box::new(Crashed)));
        }
        // A row already at `index` is another driver's; a gap is a driver that lost track, and writing past it would hide that.
        match index.cmp(&state.rows.len()) {
            std::cmp::Ordering::Less => Err(HistoryFailed::RowTaken),
            std::cmp::Ordering::Greater => Err(HistoryFailed::StoreBroke(Box::new(Crashed))),
            std::cmp::Ordering::Equal => {
                state.rows.push(message.clone());
                Ok(())
            }
        }
    }
}
