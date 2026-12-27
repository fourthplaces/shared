//! OpenRouter, the writing vendor (design 6.2). Private: nothing here leaves the crate. `classify` is the only
//! place a status code or an error field is read, and `failed` is the only place what a failed request costs is
//! decided.

use std::sync::Arc;

use async_trait::async_trait;
use budget::{FailCost, Usd};
use reqwest::header::HeaderValue;
use serde_json::{json, Map, Value};

use crate::answer::OurSide;
use crate::http::{self, Http, NoReply};
use crate::layout;
use crate::models::{Model, Vendor};
use crate::money::{dollars_to_micro, Bill};
use crate::chat::Turn;
use crate::vendor::{Called, EmbedCall, EmbedReply, Embedder, Ending, Finish, RequestFailed, Usage, WriteCall, WriteReply, Writer};

const DEFAULT_BASE_URL: &str = "https://openrouter.ai/api/v1";

/// The name the file part carries. The vendor reads a file by its type; the name is a label and names nothing about the page.
const PAGE_FILENAME: &str = "page.pdf";

/// A 402 or 429 that only says "too many in flight" is the world; any other 402 is an empty account.
const IN_FLIGHT_LIMIT: &str = "openrouter_in_flight_budget";

/// What this vendor's failed request came to. Module-private vocabulary: the other vendors have their own, so none
/// of them carries a case it can never receive. Raw numbers and short type tokens only, never a vendor's sentence.
#[derive(Debug)]
pub(crate) enum Fault {
    NoReply(NoReply),
    /// A 2xx whose body is not JSON, or has no usable shape.
    Garbled,
    /// A 2xx whose body holds an `error` object and no answer.
    ErrorObject,
    /// `routed`: the body names a `failed_routing_step`, which is OpenRouter's own router saying no endpoint of the model takes this request's shape. No vendor
    /// was reached and nothing about the account, key or model is wrong (measured once, 2026-10-20: a named `tool_choice` on Haiku 5.5, a 404 with no usage and no provider).
    Status { code: u16, limit_source: Option<String>, routed: bool },
    /// The request never left: the adapter was not ready (a key that cannot be a header, no HTTP client). The verbs
    /// check `ready` first, so this is only what a send that skipped that check would report.
    NotSent(OurSide),
}

impl From<NoReply> for Fault {
    fn from(no_reply: NoReply) -> Fault {
        Fault::NoReply(no_reply)
    }
}

struct Transport {
    client: reqwest::Client,
    auth: HeaderValue,
}

pub(crate) struct OpenRouter {
    setup: Result<Transport, OurSide>,
    base_url: String,
}

impl OpenRouter {
    /// `None` is a process that writes and embeds nothing (`AiClient::without_keys`): every call ends `OnOurSide`, free, before any hold.
    pub(crate) fn new(key: Option<&str>, http: Http) -> OpenRouter {
        let setup = match (http, key.map(http::bearer)) {
            (Http::Ready(client), Some(Some(auth))) => Ok(Transport { client, auth }),
            (Http::Ready(_), Some(None)) => Err(OurSide::KEY_REFUSED),
            (Http::Ready(_), None) => Err(OurSide::NO_WRITER_KEY),
            (Http::Broken, _) => Err(OurSide::NO_HTTP_CLIENT),
        };
        OpenRouter {
            setup,
            base_url: DEFAULT_BASE_URL.to_owned(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_base_url(mut self, base_url: impl Into<String>) -> OpenRouter {
        self.base_url = base_url.into().trim_end_matches('/').to_owned();
        self
    }

    fn chat_url(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    fn embeddings_url(&self) -> String {
        format!("{}/embeddings", self.base_url)
    }
}

#[async_trait]
impl Writer for OpenRouter {
    fn vendor_for(&self, _model: &Model) -> Vendor {
        Vendor::OpenRouter
    }

    fn ready_for(&self, _model: &Model) -> Result<(), OurSide> {
        match &self.setup {
            Ok(_) => Ok(()),
            Err(why) => Err(*why),
        }
    }

    fn encode(&self, call: &WriteCall) -> Result<Vec<u8>, OurSide> {
        encode(call)
    }

    async fn send(&self, _model: Model, body: Vec<u8>, _input: Option<Arc<Value>>) -> Result<WriteReply, RequestFailed> {
        self.exchange(body).await.map_err(failed)
    }
}

#[async_trait]
impl Embedder for OpenRouter {
    fn vendor_for(&self, _model: &Model) -> Vendor {
        Vendor::OpenRouter
    }

    fn ready_for(&self, _model: &Model) -> Result<(), OurSide> {
        match &self.setup {
            Ok(_) => Ok(()),
            Err(why) => Err(*why),
        }
    }

    fn encode(&self, call: &EmbedCall) -> Result<Vec<u8>, OurSide> {
        encode_embed(call)
    }

    async fn send(&self, _model: Model, body: Vec<u8>) -> Result<EmbedReply, RequestFailed> {
        self.exchange_embed(body).await.map_err(failed)
    }
}

impl OpenRouter {
    async fn exchange_embed(&self, body: Vec<u8>) -> Result<EmbedReply, Fault> {
        let transport = match &self.setup {
            Ok(t) => t,
            Err(why) => return Err(Fault::NotSent(*why)),
        };
        let url = self.embeddings_url();
        let (code, bytes) = http::post(&transport.client, &url, &transport.auth, body).await?;
        if (200..300).contains(&code) {
            read_embed_reply(&bytes)
        } else {
            Err(read_failure(code, &bytes))
        }
    }
}

impl OpenRouter {
    async fn exchange(&self, body: Vec<u8>) -> Result<WriteReply, Fault> {
        let transport = match &self.setup {
            Ok(t) => t,
            Err(why) => return Err(Fault::NotSent(*why)),
        };
        let url = self.chat_url();
        let (code, bytes) = http::post(&transport.client, &url, &transport.auth, body).await?;
        if (200..300).contains(&code) {
            read_reply(&bytes)
        } else {
            Err(read_failure(code, &bytes))
        }
    }
}

/// Free functions so the scripted vendor under `fakes` runs the SAME encoding and the SAME sorting of endings as
/// the real one: only the network is replaced.
pub(crate) fn encode(call: &WriteCall) -> Result<Vec<u8>, OurSide> {
    let mut body = Map::new();
    body.insert("model".to_owned(), json!(call.model.slug()));
    let mut messages = vec![json!({ "role": "system", "content": call.system })];
    for (at, turn) in call.turns.iter().enumerate() {
        messages.push(match turn {
            // The page rides on the first user turn as a file part (OpenRouter's PDF input, `file_data` a data URL);
            // a shared `Cached` prefix rides as block 0 with `cache_control: ephemeral` ahead of the varying turn text.
            Turn::User { text } => match (&call.picture, &call.cached_prefix, at) {
                (Some(page), _, 0) if page.is_pdf() => json!({
                    "role": "user",
                    "content": [
                        { "type": "text", "text": text },
                        { "type": "file", "file": { "filename": PAGE_FILENAME, "file_data": page.data_url() } },
                    ],
                }),
                (Some(image), _, 0) => json!({
                    "role": "user",
                    "content": [
                        { "type": "text", "text": text },
                        { "type": "image_url", "image_url": { "url": image.data_url() } },
                    ],
                }),
                (None, Some(prefix), 0) => json!({
                    "role": "user",
                    "content": [
                        { "type": "text", "text": prefix, "cache_control": { "type": "ephemeral" } },
                        { "type": "text", "text": text },
                    ],
                }),
                _ => json!({ "role": "user", "content": text }),
            },
            Turn::Assistant { text, calls, .. } => assistant_message(text, calls),
            Turn::ToolResult { call_id, text } => json!({ "role": "tool", "tool_call_id": call_id, "content": text }),
        });
    }
    if let Some(repair) = &call.repair {
        messages.push(json!({ "role": "assistant", "content": repair.reply }));
        messages.push(json!({ "role": "user", "content": layout::repair_ask(&repair.error) }));
    }
    body.insert("messages".to_owned(), Value::Array(messages));
    body.insert("max_tokens".to_owned(), json!(call.max_tokens));
    body.insert("stream".to_owned(), json!(false));
    body.insert(
        "response_format".to_owned(),
        json!({
            "type": "json_schema",
            "json_schema": { "name": call.schema_name, "strict": true, "schema": &*call.schema },
        }),
    );
    // Tools beside the strict answer (measured at Luna, Haiku 5.5 and Mercury, 2026-10-20: 200 on all three). `auto` or `none` only: a NAMED tool_choice has no
    // endpoint on Haiku 5.5 under `require_parameters` (OpenRouter's router answers 404), and `none` is what a chat's last request is sent.
    if let Some(tools) = &call.tools {
        let offered: Vec<Value> = tools
            .offered
            .iter()
            .map(|tool| json!({ "type": "function", "function": { "name": tool.name, "description": tool.description, "strict": true, "parameters": tool.parameters } }))
            .collect();
        body.insert("tools".to_owned(), Value::Array(offered));
        body.insert("tool_choice".to_owned(), json!(if tools.callable { "auto" } else { "none" }));
    }
    // Our text goes only to vendors that do not keep it (Q6), and only to endpoints that honour the schema: a model
    // with no such endpoint is a 503 here, not a silently unconstrained reply.
    body.insert("provider".to_owned(), json!({ "require_parameters": true, "data_collection": "deny" }));
    // At default effort Mercury spent 486 of a 512-token cap on reasoning and returned null content (#407).
    if let Some(effort) = call.model.reasoning().effort() {
        body.insert("reasoning".to_owned(), json!({ "effort": effort }));
    }
    if call.picture.as_ref().is_some_and(crate::picture::Picture::is_pdf) {
        // Named, never left to default: with no engine named a model that cannot take the file falls back to `mistral-ocr`, a per-page fee outside
        // tokens that our rates do not price. `native` hands the file to the model and is billed as input tokens, and a model that cannot take it
        // answers with a status that `classify` sorts.
        body.insert("plugins".to_owned(), json!([{ "id": "file-parser", "pdf": { "engine": "native" } }]));
    }
    match serde_json::to_vec(&Value::Object(body)) {
        Ok(bytes) => Ok(bytes),
        Err(_) => Err(OurSide::REQUEST_UNWRITABLE),
    }
}

/// An assistant message as the vendor wants it back: a reply that called tools carries `tool_calls` and, when it wrote no words, a null `content` (an empty text
/// block is refused by the vendors that read one as a block).
fn assistant_message(text: &str, calls: &[Called]) -> Value {
    if calls.is_empty() {
        return json!({ "role": "assistant", "content": text });
    }
    let calls: Vec<Value> = calls.iter().map(|call| json!({ "id": call.id, "type": "function", "function": { "name": call.name, "arguments": call.arguments } })).collect();
    let content = if text.is_empty() { Value::Null } else { json!(text) };
    json!({ "role": "assistant", "content": content, "tool_calls": calls })
}

/// The embeddings request. `data_collection: deny` is the same promise every other call here makes: our text goes only to vendors that do not keep it.
/// `encoding_format: float` is named and not left to the vendor's default, because a base64 default would decode into the wrong numbers without an error.
pub(crate) fn encode_embed(call: &EmbedCall) -> Result<Vec<u8>, OurSide> {
    let body = json!({
        "model": call.model.slug(),
        "input": call.texts,
        "encoding_format": "float",
        "provider": { "data_collection": "deny" },
    });
    match serde_json::to_vec(&body) {
        Ok(bytes) => Ok(bytes),
        Err(_) => Err(OurSide::REQUEST_UNWRITABLE),
    }
}

/// The embeddings reply in our types: one vector per `data` entry, put back in request order by the entry's own `index`. A reply whose indices are not exactly
/// 0..n, whose vectors differ in length, or whose numbers are not numbers is garbled: nothing is guessed into place.
pub(crate) fn read_embed_reply(bytes: &[u8]) -> Result<EmbedReply, Fault> {
    let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(bytes) else {
        return Err(Fault::Garbled);
    };
    let Some(data) = root.get("data").and_then(Value::as_array) else {
        return Err(if root.contains_key("error") { Fault::ErrorObject } else { Fault::Garbled });
    };
    let mut slots: Vec<Option<Vec<f32>>> = vec![None; data.len()];
    for (position, entry) in data.iter().enumerate() {
        // The vendor's docs make `index` optional; without it the entry's position is the order.
        let index = match entry.get("index") {
            None => position,
            Some(stated) => match stated.as_u64().map(usize::try_from) {
                Some(Ok(index)) => index,
                Some(Err(_)) | None => return Err(Fault::Garbled),
            },
        };
        let Some(numbers) = entry.get("embedding").and_then(Value::as_array) else {
            return Err(Fault::Garbled);
        };
        let mut vector = Vec::with_capacity(numbers.len());
        for number in numbers {
            let Some(x) = number.as_f64() else { return Err(Fault::Garbled) };
            // f64 to f32 is the width pgvector stores; a value outside f32 turns infinite and the library's own check refuses it later.
            #[allow(clippy::cast_possible_truncation, reason = "pgvector stores f32; the vendor's numbers are far inside its range")]
            vector.push(x as f32);
        }
        match slots.get_mut(index) {
            Some(slot @ None) => *slot = Some(vector),
            Some(Some(_)) | None => return Err(Fault::Garbled),
        }
    }
    let Some(vectors) = slots.into_iter().collect::<Option<Vec<Vec<f32>>>>() else {
        return Err(Fault::Garbled);
    };
    let width = vectors.first().map_or(0, Vec::len);
    if width == 0 || vectors.iter().any(|vector| vector.len() != width) {
        return Err(Fault::Garbled);
    }
    let served_as = root.get("model").and_then(Value::as_str).map(str::to_owned);
    Ok(EmbedReply { served_as, vectors, cost: real_cost(root.get("usage")), usage: read_embed_usage(root.get("usage")) })
}

/// An embedding has no output tokens, so only `prompt_tokens` is stated; the output side is zero by the vendor's own statement.
fn read_embed_usage(usage: Option<&Value>) -> Option<Usage> {
    Some(Usage { input_tokens: usage?.get("prompt_tokens").and_then(Value::as_u64)?, output_tokens: 0 })
}

/// The scripted vendor calls this too, so a scripted fault is sorted exactly as a real one. No OpenRouter sentence says
/// a failed request is unbilled, so the hold stays counted (design 6.2).
pub(crate) fn failed(fault: Fault) -> RequestFailed {
    RequestFailed { ending: classify(&fault), cost: FailCost::unknown() }
}

fn classify(fault: &Fault) -> Ending {
    match fault {
        Fault::NoReply(NoReply::Hung | NoReply::Dropped) | Fault::ErrorObject => Ending::World,
        Fault::Garbled => Ending::Unreadable,
        Fault::NotSent(why) => Ending::Ours { why: *why, shut: false },
        Fault::Status { code, limit_source, routed } => match *code {
            429 | 408 | 500..=599 => Ending::World,
            402 if limit_source.as_deref() == Some(IN_FLIGHT_LIMIT) => Ending::World,
            402 => Ending::Ours { why: OurSide::ACCOUNT_OUT, shut: true },
            401 => Ending::Ours { why: OurSide::KEY_REFUSED, shut: true },
            // A router 404 is about THIS request's shape, so it must not shut the window: a shut window ends every OpenRouter call from every caller for 300 s, and
            // `shut` is for account-wide failures (a bad key or no credit), not a model's absence.
            404 if *routed => Ending::Ours { why: OurSide::NO_ENDPOINT_FOR_REQUEST, shut: false },
            404 => Ending::Ours { why: OurSide::MODEL_GONE, shut: false },
            400 => Ending::Ours { why: OurSide::REQUEST_REJECTED, shut: false },
            // A status no source says the world caused stops loudly: a paid fall-through would only hide it.
            _ => Ending::Ours { why: OurSide::UNRECOGNISED_STATUS, shut: false },
        },
    }
}

/// The reply, in our types. The vendor's words (a refusal's text, an error message) are read for their presence and
/// dropped.
pub(crate) fn read_reply(bytes: &[u8]) -> Result<WriteReply, Fault> {
    let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(bytes) else {
        return Err(Fault::Garbled);
    };
    let Some(choice) = root.get("choices").and_then(Value::as_array).and_then(|c| c.first()) else {
        return Err(if root.contains_key("error") { Fault::ErrorObject } else { Fault::Garbled });
    };
    let message = choice.get("message");
    // A reasoning-starved cut sends null content; that is "empty", and the verb treats empty as unreadable.
    let content = message.and_then(|m| m.get("content")).and_then(Value::as_str).unwrap_or("").to_owned();
    let vendor_refused = match message.and_then(|m| m.get("refusal")) {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    };
    let finish = match choice.get("finish_reason").and_then(Value::as_str) { // standard: OpenRouter API reference, "Responses", finish_reason (the OpenAI chat-completions values)
        Some("stop") => Finish::Stop,
        Some("length") => Finish::Length,
        _ => Finish::Other,
    };
    let served_as = root.get("model").and_then(Value::as_str).map(str::to_owned);
    let calls = match message.and_then(|m| m.get("tool_calls")) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(list)) => match list.iter().map(read_call).collect::<Option<Vec<Called>>>() {
            Some(calls) => calls,
            // A call with no id, no name or no arguments cannot be answered: the reply has no usable shape.
            None => return Err(Fault::Garbled),
        },
        Some(_) => return Err(Fault::Garbled),
    };
    Ok(WriteReply { served_as, content, finish, vendor_refused, cost: real_cost(root.get("usage")), usage: read_usage(root.get("usage")), calls })
}

/// One of the reply's `tool_calls`. The arguments are the model's own text; a vendor that sends an object instead of text is read as the object's JSON.
fn read_call(call: &Value) -> Option<Called> {
    let function = call.get("function")?;
    let arguments = match function.get("arguments")? {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    Some(Called { id: call.get("id")?.as_str()?.to_owned(), name: function.get("name")?.as_str()?.to_owned(), arguments })
}

/// The token counts OpenRouter states beside the cost (`usage.prompt_tokens`, `usage.completion_tokens`). Read, not priced: the bill is
/// `usage.cost`, because a rate times a count would be wrong on the listing's price steps (see `LUNA`'s note).
fn read_usage(usage: Option<&Value>) -> Option<Usage> {
    let usage = usage?;
    Some(Usage {
        input_tokens: usage.get("prompt_tokens").and_then(Value::as_u64)?,
        output_tokens: usage.get("completion_tokens").and_then(Value::as_u64)?,
    })
}

/// OpenRouter reports the real cost of each call in `usage.cost` (P3, 2026-10-06), and that is what budget books.
/// When a request is routed through a BYOK provider key (`usage.is_byok: true`), OpenRouter reports `usage.cost: 0`
/// and places the actual upstream charge in `usage.cost_details.upstream_inference_cost`.
/// A missing figure is `unknown` and so is a stated zero: a zero is only ever `free()`, and nothing here can prove
/// "no charge" from a number, so the hold stays counted instead of the money going invisible.
fn real_cost(usage: Option<&Value>) -> Bill {
    let cost_opt = usage.and_then(|u| {
        let is_byok = u.get("is_byok").and_then(Value::as_bool).unwrap_or(false);
        if is_byok {
            u.get("cost_details")
                .and_then(|d| d.get("upstream_inference_cost"))
                .and_then(Value::as_f64)
                .or_else(|| u.get("cost").and_then(Value::as_f64))
        } else {
            u.get("cost").and_then(Value::as_f64)
        }
    });
    let stated = cost_opt.and_then(dollars_to_micro);
    match stated.map(Usd::from_micro_usd) {
        Some(Ok(usd)) if usd != Usd::ZERO => Bill::stated(usd),
        _ => Bill::unknown(),
    }
}

/// A non-2xx answer reduced to its status and the one field `classify` reads. The message is dropped: OpenRouter's
/// moderation 403 echoes the flagged input.
fn read_failure(code: u16, bytes: &[u8]) -> Fault {
    let metadata = match serde_json::from_slice::<Value>(bytes) {
        Ok(body) => body.get("error").and_then(|e| e.get("metadata")).cloned(),
        Err(_) => None,
    };
    let limit_source = metadata.as_ref().and_then(|m| m.get("limit_source")).and_then(Value::as_str).map(str::to_owned);
    let routed = metadata.as_ref().and_then(|m| m.get("failed_routing_step")).is_some_and(Value::is_string);
    Fault::Status { code, limit_source, routed }
}

#[cfg(test)]
mod embed_tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, reason = "unit tests assert by panicking")]
    use super::*;
    use crate::fakes::{Reply, Script};
    use crate::answer::EmbedReason;
    use crate::models::TEXT_EMBEDDING_3_SMALL;
    use crate::AiClient;
    use budget::fakes::FakeLedger;
    use clock::{Clock, Time};

    // The shape OpenRouter documents for POST /api/v1/embeddings (read 2026-10-13), vectors shortened.
    const DOCUMENTED: &str = r#"{"object":"list","id":"embd-1","model":"openai/text-embedding-3-small","data":[
        {"object":"embedding","embedding":[0.5,0.25],"index":1},{"object":"embedding","embedding":[0.1,0.2],"index":0}],
        "usage":{"prompt_tokens":8,"total_tokens":8,"cost":0.0001}}"#;

    #[test]
    fn a_reply_is_put_back_in_request_order_and_its_tokens_and_cost_are_read() {
        let reply = read_embed_reply(DOCUMENTED.as_bytes()).expect("read");
        assert_eq!(reply.vectors, vec![vec![0.1, 0.2], vec![0.5, 0.25]]);
        assert_eq!(reply.usage, Some(Usage { input_tokens: 8, output_tokens: 0 }));
        assert_eq!(reply.cost, real_cost(Some(&serde_json::json!({"cost": 0.0001}))));
    }

    #[test]
    fn a_reply_with_a_gap_a_repeat_or_uneven_widths_is_garbled() {
        for body in [
            r#"{"data":[{"embedding":[1.0],"index":1}]}"#,
            r#"{"data":[{"embedding":[1.0],"index":0},{"embedding":[2.0],"index":0}]}"#,
            r#"{"data":[{"embedding":[1.0]},{"embedding":[2.0,3.0]}]}"#,
            r#"{"data":[]}"#,
        ] {
            assert!(matches!(read_embed_reply(body.as_bytes()), Err(Fault::Garbled)), "{body}");
        }
    }

    fn client(steps: Vec<Reply>, ledger: &FakeLedger) -> (AiClient, budget::Spend) {
        let (clock, _c) = Clock::manual(Time::UNIX_EPOCH);
        (AiClient::scripted(Script::new().on(&TEXT_EMBEDDING_3_SMALL, steps), clock), ledger.paying())
    }

    #[tokio::test]
    async fn the_verb_books_one_row_returns_vectors_in_order_and_refuses_bad_input_free() {
        let ledger = FakeLedger::open();
        let (ai, spend) = client(vec![Reply::vectors(vec![vec![1.0, 0.0], vec![0.0, 1.0]])], &ledger);
        let done = ai.embed(&TEXT_EMBEDDING_3_SMALL, &["a", "b"], &spend).await.expect("answered");
        assert_eq!(done.answer.into_rows(), [vec![1.0, 0.0], vec![0.0, 1.0]]);
        assert_eq!((done.receipts.len(), ledger.reservations().len()), (1, 1));
        for texts in [&[][..], &[""][..]] {
            let Err(refused) = ai.embed(&TEXT_EMBEDDING_3_SMALL, texts, &spend).await else { panic!("refused") };
            assert!(matches!(refused.reason, EmbedReason::OnOurSide(_)) && refused.receipts.is_empty());
        }
        assert_eq!(ledger.reservations().len(), 1, "a refusal books nothing");
    }

    #[tokio::test]
    async fn a_short_count_and_another_model_are_refused_after_the_row_is_booked() {
        let ledger = FakeLedger::open();
        let (ai, spend) = client(vec![Reply::vectors(vec![vec![0.5; 3]]), Reply::WrongModel], &ledger);
        let Err(short) = ai.embed(&TEXT_EMBEDDING_3_SMALL, &["a", "b"], &spend).await else { panic!("short") };
        assert!(matches!(short.reason, EmbedReason::Unreadable) && short.receipts.len() == 1);
        let Err(other) = ai.embed(&TEXT_EMBEDDING_3_SMALL, &["a"], &spend).await else { panic!("other") };
        assert!(matches!(other.reason, EmbedReason::OnOurSide(OurSide::SERVED_ANOTHER_MODEL)));
    }

    #[tokio::test]
    async fn an_empty_allowance_is_a_money_stop_not_a_failure() {
        let ledger = FakeLedger::capped(budget::Usd::from_micro_usd(1).expect("sum"));
        let (ai, spend) = client(vec![Reply::vectors_by(|_| vec![1.0])], &ledger);
        let Err(stopped) = ai.embed(&TEXT_EMBEDDING_3_SMALL, &["a text with some length to it"], &spend).await else { panic!("stopped") };
        assert!(stopped.money_stopped() && stopped.receipts.is_empty());
    }

    /// OpenRouter's own reply to one embedding call (2026-10-13; vector cut to 8 numbers, `embedding_length` added by the recorder).
    const RECORDED_EMBED_REPLY: &str = include_str!("../tests/recorded/openrouter-embed-text-embedding-3-small-200.json");

    #[test]
    fn a_recorded_embedding_reply_reports_a_name_the_model_accepts() {
        let reply = read_embed_reply(RECORDED_EMBED_REPLY.as_bytes()).expect("read");
        let served = reply.served_as.as_deref().expect("the reply names a model");
        // The request slug was `openai/text-embedding-3-small`; the vendor drops the prefix. Refusing it was the bug that stopped every embed.
        assert_eq!(served, "text-embedding-3-small");
        assert!(TEXT_EMBEDDING_3_SMALL.model().reported_as(served), "a real, good reply must not be refused as another model");
        assert_eq!(reply.usage, Some(Usage { input_tokens: 6, output_tokens: 0 }));
        assert_eq!(reply.vectors.len(), 1);
    }

    #[test]
    fn byok_reply_reads_upstream_inference_cost_instead_of_zero() {
        let byok = serde_json::json!({
            "cost": 0.0,
            "is_byok": true,
            "cost_details": { "upstream_inference_cost": 0.00021 }
        });
        assert_eq!(real_cost(Some(&byok)), Bill::stated(Usd::from_micro_usd(210).expect("usd")));
        let byok_missing = serde_json::json!({ "cost": 0.0, "is_byok": true });
        assert_eq!(real_cost(Some(&byok_missing)), Bill::unknown());
        let non_byok_zero = serde_json::json!({ "cost": 0.0, "is_byok": false });
        assert_eq!(real_cost(Some(&non_byok_zero)), Bill::unknown());
    }
}
