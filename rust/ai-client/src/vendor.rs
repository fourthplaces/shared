//! The private seam (design section 6). Nothing here is public, so it can change freely: it buys the fake seam, the
//! attempt machinery written once for all three verbs, and a second writing vendor as one more impl. No vendor type or
//! vendor word crosses it: a reply is already decoded to OUR types, and a failure is already sorted by the vendor
//! file that read it, into `RequestFailed`.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use budget::FailCost;
use bytes::Bytes;
use http_body_util::combinators::BoxBody;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::answer::OurSide;
use crate::chat::Turn;
use crate::check::ChoiceOption;
use crate::http::AuthedHttp;
use crate::models::{Model, Vendor};
use crate::money::Bill;
use crate::picture::Picture;
use crate::transcribe::Transcript;

/// What a failed request means for the call, decided in one place per vendor: the `failed` function of the vendor
/// file that read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ending {
    /// The world: a retry elsewhere or later could succeed.
    World,
    /// A reply came and could not be used.
    Unreadable,
    /// The input is over the vendor's limit.
    TooBig,
    /// Something WE own is wrong, so another model would not fix it and a paid fall-through would only hide it.
    /// `shut`: also close this vendor's window, because a person must fix it.
    Ours { why: OurSide, shut: bool },
    /// The caller's `budget::Spend` was cancelled while this attempt was already in flight: the HTTP
    /// future was dropped promptly and settled `Unknown` (never falsely `$0`), and the verb must
    /// stop immediately without trying another model.
    Cancelled,
}

/// What a failed paid request means, decided by the adapter that read it: what the verb does next AND what budget
/// books. Both come from the same raw fact, so one place decides both. No status code, timeout or message becomes a
/// free error anywhere else (`budget/src/cost.rs:128-132`).
#[derive(Debug)]
pub(crate) struct RequestFailed {
    pub(crate) ending: Ending,
    pub(crate) cost: FailCost,
}

impl RequestFailed {
    /// The attempt's own time limit fired. The machinery's fact, not a vendor's: the vendor may still be working, so
    /// the cost is unknown, never free.
    pub(crate) fn gave_up() -> RequestFailed {
        RequestFailed { ending: Ending::World, cost: FailCost::unknown() }
    }

    /// The caller's `budget::Spend` was cancelled while the HTTP request was in flight. The socket/stream
    /// was dropped immediately; because bytes may already have been flushed, the cost is unknown, never free.
    pub(crate) fn cancelled() -> RequestFailed {
        RequestFailed { ending: Ending::Cancelled, cost: FailCost::unknown() }
    }
}

/// A reply that carries its own bill.
pub(crate) trait Priced {
    fn bill(&self) -> Bill;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Finish {
    Stop,
    Length,
    Other,
}

/// What a model is told on its one repair ask: its own reply, and why that reply did not decode.
#[derive(Clone)]
pub(crate) struct Repair {
    pub(crate) reply: String,
    /// Our decoder's words about the model's own reply (a parse position, a type name, a value the model wrote),
    /// never the caller's input and never vendor text. For a call with `.validate` it can also be the caller's check's words about what the
    /// model wrote: the model is shown them, so a caller words them about the answer and puts nothing in them it would not show it.
    pub(crate) error: String,
    /// Per-model upper bound on the encoded repair request (`first_body_len + prompt.repair_headroom()`),
    /// enforced inside `send_one` before `request_byte_limit` so `Prompt::reservation_for` is a
    /// mathematically sound upper bound on both asks.
    pub(crate) max_body_bytes: Option<usize>,
}

/// A function the model calls, as the vendor is offered it: the name, the words the model reads, and the schema in the vendor's dialect.
#[derive(Debug, Clone)]
pub(crate) struct WireTool {
    pub(crate) name: String,
    pub(crate) description: String,
    pub(crate) parameters: Value,
}

/// The tools offered beside the strict answer. `callable` is false on a chat's last request: the tools are still listed (a conversation that holds calls must name
/// them, or a vendor refuses it) but the model may not call one, which is `tool_choice: none`.
#[derive(Debug, Clone)]
pub(crate) struct Tools {
    pub(crate) offered: Vec<WireTool>,
    pub(crate) callable: bool,
}

/// A tool call a model wrote, as the vendor numbered it. `arguments` is the model's own text, parsed only when the tool is run: a call that will not parse is
/// answered to the model, never dropped. The id is the vendor's and is only sent back beside the result; the number a tool keys its work by is its place in the
/// history, never this.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Called {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) arguments: String,
}

/// One writing request, before it is encoded for a vendor.
#[derive(Clone)]
pub(crate) struct WriteCall {
    pub(crate) model: Model,
    pub(crate) system: String,
    /// The conversation so far, oldest first. A plain ask is one `User` turn.
    pub(crate) turns: Arc<[Turn]>,
    pub(crate) max_tokens: u32,
    pub(crate) schema_name: &'static str,
    pub(crate) schema: Arc<Value>,
    /// The page the model is asked to read, for a `Prompt<Picture, O>`; `None` for every other ask. It rides on the first user turn.
    pub(crate) picture: Option<Picture>,
    /// Shared prefix laid out before the first user turn and marked `cache_control: ephemeral` on
    /// the wire, for `Prompt<Cached<P, I>, O>`; `None` for every other ask.
    pub(crate) cached_prefix: Option<String>,
    /// `Some` only on the second ask to one model: the conversation then also holds that model's reply and the
    /// error.
    pub(crate) repair: Option<Repair>,
    /// The tools offered beside the strict answer; `None` for every ask that is not a chat's.
    pub(crate) tools: Option<Arc<Tools>>,
    /// The input as JSON. The real vendor never reads it; the scripted one answers by it, as the decider's `send` is given the check's name, which its wire has no place for.
    pub(crate) input: Option<Arc<Value>>,
}

/// The tokens the vendor says it counted for one call, as it reported them. `output_tokens` includes reasoning tokens (OpenRouter's
/// `completion_tokens` does), which is the same count `max_tokens` caps. Both or neither: a half-reported usage is no usage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Usage {
    pub(crate) input_tokens: u64,
    pub(crate) output_tokens: u64,
}

pub(crate) struct WriteReply {
    /// The model the vendor says it served; checked against the slug sent.
    pub(crate) served_as: Option<String>,
    /// Empty when the vendor sent null: a reasoning-starved cut has no content.
    pub(crate) content: String,
    pub(crate) finish: Finish,
    /// The vendor's own typed refusal field was non-null.
    pub(crate) vendor_refused: bool,
    pub(crate) cost: Bill,
    /// What the vendor counted; `None` when the 200 did not state it. It books nothing (`cost` is what budget settles on): it is kept so the
    /// hold's token basis and the real tokens can be set side by side, call by call.
    pub(crate) usage: Option<Usage>,
    /// The tool calls the model wrote, in order; empty for every reply that is an answer.
    pub(crate) calls: Vec<Called>,
}

impl Priced for WriteReply {
    fn bill(&self) -> Bill {
        self.cost
    }
}

#[async_trait]
pub(crate) trait Writer: Send + Sync + 'static {
    /// Which vendor door this writer will use for `model`.
    fn vendor_for(&self, model: &Model) -> Vendor;
    /// Free. `Err` is fixed words: a key that cannot be sent is known before any hold, so nothing is booked.
    fn ready_for(&self, model: &Model) -> Result<(), OurSide>;
    /// Free and pure: the bytes that would be sent, which is also what the hold is sized on.
    fn encode(&self, call: &WriteCall) -> Result<Vec<u8>, OurSide>;
    /// `WriteReply.served_as` is checked against the model's slug by the verb. `input` is the call's input as JSON, for the scripted vendor alone.
    async fn send(&self, model: Model, body: Vec<u8>, input: Option<Arc<Value>>) -> Result<WriteReply, RequestFailed>;
}

/// One embedding request, before it is encoded for a vendor.
#[derive(Clone)]
pub(crate) struct EmbedCall {
    pub(crate) model: Model,
    pub(crate) texts: Vec<String>,
}

pub(crate) struct EmbedReply {
    /// The model the vendor says it served; checked against the slug sent.
    pub(crate) served_as: Option<String>,
    /// One vector per text, already put back in the order of the request (the vendor numbers them).
    pub(crate) vectors: Vec<Vec<f32>>,
    pub(crate) cost: Bill,
    /// What the vendor counted; books nothing, as `WriteReply.usage`.
    pub(crate) usage: Option<Usage>,
}

impl Priced for EmbedReply {
    fn bill(&self) -> Bill {
        self.cost
    }
}

#[async_trait]
pub(crate) trait Embedder: Send + Sync + 'static {
    /// Which vendor door this embedder will use for `model`.
    fn vendor_for(&self, model: &Model) -> Vendor;
    /// Free. `Err` is fixed words: a key that cannot be sent is known before any hold, so nothing is booked.
    fn ready_for(&self, model: &Model) -> Result<(), OurSide>;
    /// Free and pure: the bytes that would be sent, which is also what the hold is sized on.
    fn encode(&self, call: &EmbedCall) -> Result<Vec<u8>, OurSide>;
    async fn send(&self, model: Model, body: Vec<u8>) -> Result<EmbedReply, RequestFailed>;
}

/// One closed question for Jev.
pub(crate) struct JevCall {
    pub(crate) state: Value,
    pub(crate) instructions: &'static str,
    /// Sorted by key: the order sent.
    pub(crate) options: Vec<ChoiceOption>,
}

/// Jev's answer as it arrived, before it is checked against the options we asked.
pub(crate) struct RawPick {
    pub(crate) choice: String,
    pub(crate) probabilities: Vec<(String, f64)>,
    pub(crate) confidence: Option<f64>,
}

pub(crate) struct JevReply {
    pub(crate) served_as: Option<String>,
    /// `None` when the 200 held no readable answer to our question; the bill is still stated if usage was present.
    pub(crate) pick: Option<RawPick>,
    pub(crate) cost: Bill,
}

impl Priced for JevReply {
    fn bill(&self) -> Bill {
        self.cost
    }
}

#[async_trait]
pub(crate) trait Decider: Send + Sync + 'static {
    fn ready(&self) -> Result<(), OurSide>;
    fn encode(&self, call: &JevCall) -> Result<Vec<u8>, OurSide>;
    /// `check` is the name of the check being asked. Jev's wire has no place for it (a request is a state and a question, never a name), so it
    /// travels beside the body: the writer's name rides in `response_format`, and this is the same fact for the vendor that has no such field.
    /// The real adapter has no use for it; the scripted one answers by it.
    async fn send(&self, check: &'static str, body: Vec<u8>) -> Result<JevReply, RequestFailed>;
}

/// The caller's audio, boxed so the vendor trait stays object-safe. `BoxBody` and not its `Unsync` sibling: reqwest
/// takes only a body that is `Sync`.
pub(crate) type AudioBody = BoxBody<Bytes, BodyFailed>;

/// The audio body ended in an error. It carries no text: a store's error can hold an address or a path, and what
/// matters here is only WHOSE fault it was, which `http` finds on the request error's source chain.
#[derive(Debug)]
pub(crate) struct BodyFailed;

impl fmt::Display for BodyFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("audio source failed")
    }
}

impl std::error::Error for BodyFailed {}

/// A finished transcription. `served_by` is the listed model the vendor says it used, `None` when it named a model
/// that is not on the list; the cost is already settled on that model's rate and the audio's own duration.
pub(crate) struct TranscribeReply {
    pub(crate) served_by: Option<Model>,
    pub(crate) transcript: Transcript,
    pub(crate) cost: Bill,
}

impl Priced for TranscribeReply {
    fn bill(&self) -> Bill {
        self.cost
    }
}

#[async_trait]
pub(crate) trait Hearer: Send + Sync + 'static {
    /// Free. Hands back the HTTP client with the key already in its header, or the reason it cannot be built. `send`
    /// takes that value, so "not ready" has no way to reach `send` and the vendor's fault has no `NotSent` arm.
    fn ready(&self) -> Result<AuthedHttp, OurSide>;
    /// One upload, one job for the whole list, one reply. `at_most` is the caller's stated longest length, the same one
    /// the hold was sized on. The body is consumed once and never re-read: a retry is the
    /// caller opening a fresh body. `TranscribeReply.served_by` is the listed model the vendor says ran.
    async fn send(&self, http: AuthedHttp, models: &'static [Model], audio: AudioBody, at_most: Duration) -> Result<TranscribeReply, RequestFailed>;
}
