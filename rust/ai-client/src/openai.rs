//! Direct OpenAI adapter (Chat Completions + Embeddings). Private: nothing here leaves the crate.
//! `classify` is the only place a status code or error field is read, and `failed` is the only place
//! what a failed request costs is decided. Direct replies state token usage rather than a dollar
//! figure, so cost settles as `Bill::listed` (`CallCost::at_price`) from `models.rs`'s single price table.

use std::sync::Arc;

use async_trait::async_trait;
use budget::{FailCost, Usd};
use reqwest::header::HeaderValue;
use serde_json::{json, Map, Value};

use crate::answer::OurSide;
use crate::chat::Turn;
use crate::http::{self, Http, NoReply};
use crate::layout;
use crate::models::{Billing, Model, Vendor};
use crate::money::Bill;
use crate::vendor::{
    Called, EmbedCall, EmbedReply, Embedder, Ending, Finish, RequestFailed, Usage, WriteCall,
    WriteReply, Writer,
};

const DEFAULT_BASE_URL: &str = "https://api.openai.com/v1";
const PAGE_FILENAME: &str = "page.pdf";

/// What this vendor's failed request came to. Raw numbers and short machine type/code tokens only;
/// vendor error messages are never retained.
#[derive(Debug)]
pub(crate) enum Fault {
    NoReply(NoReply),
    Garbled,
    ErrorObject,
    Status {
        code: u16,
        error_type: Option<String>,
        error_code: Option<String>,
    },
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

pub(crate) struct OpenAi {
    setup: Result<Transport, OurSide>,
    base_url: String,
}

impl OpenAi {
    pub(crate) fn new(key: &str, http: Http) -> OpenAi {
        let auth = if key.trim().is_empty() {
            None
        } else {
            http::bearer(key)
        };
        let setup = match (http, auth) {
            (Http::Ready(client), Some(auth)) => Ok(Transport { client, auth }),
            (Http::Ready(_), None) => Err(OurSide::KEY_REFUSED),
            (Http::Broken, _) => Err(OurSide::NO_HTTP_CLIENT),
        };
        OpenAi {
            setup,
            base_url: DEFAULT_BASE_URL.to_owned(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_base_url(mut self, base_url: impl Into<String>) -> OpenAi {
        self.base_url = base_url.into().trim_end_matches('/').to_owned();
        self
    }

    fn chat_url(&self) -> String {
        format!("{}/chat/completions", self.base_url)
    }

    fn embeddings_url(&self) -> String {
        format!("{}/embeddings", self.base_url)
    }

    async fn exchange(&self, model: Model, body: Vec<u8>) -> Result<WriteReply, Fault> {
        let transport = match &self.setup {
            Ok(t) => t,
            Err(why) => return Err(Fault::NotSent(*why)),
        };
        let url = self.chat_url();
        let (code, bytes) = http::post(&transport.client, &url, &transport.auth, body).await?;
        if (200..300).contains(&code) {
            read_reply(model, &bytes)
        } else {
            Err(read_failure(code, &bytes))
        }
    }

    async fn exchange_embed(&self, model: Model, body: Vec<u8>) -> Result<EmbedReply, Fault> {
        let transport = match &self.setup {
            Ok(t) => t,
            Err(why) => return Err(Fault::NotSent(*why)),
        };
        let url = self.embeddings_url();
        let (code, bytes) = http::post(&transport.client, &url, &transport.auth, body).await?;
        if (200..300).contains(&code) {
            read_embed_reply(model, &bytes)
        } else {
            Err(read_failure(code, &bytes))
        }
    }
}

#[async_trait]
impl Writer for OpenAi {
    fn vendor_for(&self, _model: &Model) -> Vendor {
        Vendor::OpenAi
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

    async fn send(&self, model: Model, body: Vec<u8>, _input: Option<Arc<Value>>) -> Result<WriteReply, RequestFailed> {
        self.exchange(model, body).await.map_err(failed)
    }
}

#[async_trait]
impl Embedder for OpenAi {
    fn vendor_for(&self, _model: &Model) -> Vendor {
        Vendor::OpenAi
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

    async fn send(&self, model: Model, body: Vec<u8>) -> Result<EmbedReply, RequestFailed> {
        self.exchange_embed(model, body).await.map_err(failed)
    }
}

pub(crate) fn encode(call: &WriteCall) -> Result<Vec<u8>, OurSide> {
    let mut body = Map::new();
    let model_id = call.model.direct_slug().unwrap_or_else(|| call.model.slug());
    body.insert("model".to_owned(), json!(model_id));
    let mut messages = vec![json!({ "role": "system", "content": call.system })];
    for (at, turn) in call.turns.iter().enumerate() {
        messages.push(match turn {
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
                // OpenAI caches matching prefixes automatically (>= 1024 tokens) and rejects
                // unknown `cache_control` keys on content blocks, so send the shared prefix
                // first as a plain text block ahead of the varying turn text.
                (None, Some(prefix), 0) => json!({
                    "role": "user",
                    "content": [
                        { "type": "text", "text": prefix },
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
    body.insert("max_completion_tokens".to_owned(), json!(call.max_tokens));
    body.insert("stream".to_owned(), json!(false));
    // Privacy pin matching OpenRouter's `data_collection: "deny"`: do not store completions.
    body.insert("store".to_owned(), json!(false));
    body.insert(
        "response_format".to_owned(),
        json!({
            "type": "json_schema",
            "json_schema": {
                "name": call.schema_name,
                "strict": true,
                "schema": sanitize_schema(&call.schema),
            },
        }),
    );
    if let Some(tools) = &call.tools {
        let offered: Vec<Value> = tools
            .offered
            .iter()
            .map(|tool| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool.name,
                        "description": tool.description,
                        "strict": true,
                        "parameters": sanitize_schema(&tool.parameters),
                    }
                })
            })
            .collect();
        body.insert("tools".to_owned(), Value::Array(offered));
        body.insert("tool_choice".to_owned(), json!(if tools.callable { "auto" } else { "none" }));
    }
    if let Some(effort) = call.model.reasoning().effort() {
        // OpenAI's direct API for gpt-6-* rejects OpenRouter's `"minimal"` alias; its
        // zero-reasoning tier is `"none"` (`none`, `low`, `medium`, `high`, `xhigh`).
        let direct_effort = if effort == "minimal" { "none" } else { effort };
        body.insert("reasoning_effort".to_owned(), json!(direct_effort));
    }
    match serde_json::to_vec(&Value::Object(body)) {
        Ok(bytes) => Ok(bytes),
        Err(_err) => Err(OurSide::REQUEST_UNWRITABLE),
    }
}

fn assistant_message(text: &str, calls: &[Called]) -> Value {
    if calls.is_empty() {
        return json!({ "role": "assistant", "content": text });
    }
    let calls: Vec<Value> = calls
        .iter()
        .map(|call| {
            json!({
                "id": call.id,
                "type": "function",
                "function": { "name": call.name, "arguments": call.arguments },
            })
        })
        .collect();
    let content = if text.is_empty() { Value::Null } else { json!(text) };
    json!({ "role": "assistant", "content": content, "tool_calls": calls })
}

pub(crate) fn encode_embed(call: &EmbedCall) -> Result<Vec<u8>, OurSide> {
    let model_id = call.model.direct_slug().unwrap_or_else(|| call.model.slug());
    let body = json!({
        "model": model_id,
        "input": call.texts,
        "encoding_format": "float",
    });
    match serde_json::to_vec(&body) {
        Ok(bytes) => Ok(bytes),
        Err(_err) => Err(OurSide::REQUEST_UNWRITABLE),
    }
}

pub(crate) fn read_reply(model: Model, bytes: &[u8]) -> Result<WriteReply, Fault> {
    let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(bytes) else {
        return Err(Fault::Garbled);
    };
    let Some(choice) = root.get("choices").and_then(Value::as_array).and_then(|c| c.first()) else {
        return Err(if root.contains_key("error") { Fault::ErrorObject } else { Fault::Garbled });
    };
    let message = choice.get("message");
    let content = message.and_then(|m| m.get("content")).and_then(Value::as_str).unwrap_or("").to_owned();
    let vendor_refused = match message.and_then(|m| m.get("refusal")) {
        None | Some(Value::Null) => false,
        Some(Value::String(text)) => !text.is_empty(),
        Some(_) => true,
    };
    let finish = match choice.get("finish_reason").and_then(Value::as_str) {
        Some("stop") => Finish::Stop,
        Some("length") => Finish::Length,
        _ => Finish::Other,
    };
    let served_as = root.get("model").and_then(Value::as_str).map(str::to_owned);
    let calls = match message.and_then(|m| m.get("tool_calls")) {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(list)) => match list.iter().map(read_call).collect::<Option<Vec<Called>>>() {
            Some(calls) => calls,
            None => return Err(Fault::Garbled),
        },
        Some(_) => return Err(Fault::Garbled),
    };
    let usage_raw = root.get("usage");
    let usage = read_usage(usage_raw);
    let cost = listed_write_cost(model, usage_raw, usage);
    Ok(WriteReply { served_as, content, finish, vendor_refused, cost, usage, calls })
}

fn read_call(call: &Value) -> Option<Called> {
    let function = call.get("function")?;
    let arguments = match function.get("arguments")? {
        Value::String(text) => text.clone(),
        other => other.to_string(),
    };
    Some(Called {
        id: call.get("id")?.as_str()?.to_owned(),
        name: function.get("name")?.as_str()?.to_owned(),
        arguments,
    })
}

fn read_usage(usage: Option<&Value>) -> Option<Usage> {
    let usage = usage?;
    Some(Usage {
        input_tokens: usage.get("prompt_tokens").and_then(Value::as_u64)?,
        output_tokens: usage.get("completion_tokens").and_then(Value::as_u64)?,
    })
}

/// Computes `Bill::listed` from OpenAI's reported token counts and `model`'s single rate table.
/// Cached prompt tokens (`prompt_tokens_details.cached_tokens`) are conservatively priced at 0.5x
/// input rate (never under-billing models with 50% cache discounts while honoring caching savings).
fn listed_write_cost(model: Model, raw_usage: Option<&Value>, usage: Option<Usage>) -> Bill {
    let (Some(usage), Billing::Metered(rates)) = (usage, model.billing()) else {
        return Bill::unknown();
    };
    let cached = raw_usage
        .and_then(|u| u.get("prompt_tokens_details"))
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(usage.input_tokens);
    let uncached = usage.input_tokens.saturating_sub(cached);
    let active = rates.for_input(usage.input_tokens);
    let in_rate = u128::from(active.in_per_mtok());
    let out_rate = u128::from(active.out_per_mtok());
    // Denominator 2_000_000: uncached = 2/2 (1.0x), cached = 1/2 (0.5x), output = 2/2 (1.0x).
    let numerator = u128::from(uncached)
        .saturating_mul(in_rate)
        .saturating_mul(2)
        .saturating_add(u128::from(cached).saturating_mul(in_rate))
        .saturating_add(
            u128::from(usage.output_tokens)
                .saturating_mul(out_rate)
                .saturating_mul(2),
        );
    let Ok(micro) = u64::try_from(numerator.div_ceil(2_000_000)) else {
        return Bill::unknown();
    };
    match Usd::from_micro_usd(micro) {
        Ok(usd) if usd != Usd::ZERO => Bill::listed(usd),
        _ => Bill::unknown(),
    }
}

pub(crate) fn read_embed_reply(model: Model, bytes: &[u8]) -> Result<EmbedReply, Fault> {
    let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(bytes) else {
        return Err(Fault::Garbled);
    };
    let Some(data) = root.get("data").and_then(Value::as_array) else {
        return Err(if root.contains_key("error") { Fault::ErrorObject } else { Fault::Garbled });
    };
    let mut slots: Vec<Option<Vec<f32>>> = vec![None; data.len()];
    for (position, entry) in data.iter().enumerate() {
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
            #[allow(clippy::cast_possible_truncation, reason = "pgvector stores f32; OpenAI's embeddings are far inside its range")]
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
    let usage = read_embed_usage(root.get("usage"));
    let cost = listed_embed_cost(model, usage);
    Ok(EmbedReply { served_as, vectors, cost, usage })
}

fn read_embed_usage(usage: Option<&Value>) -> Option<Usage> {
    Some(Usage {
        input_tokens: usage?.get("prompt_tokens").and_then(Value::as_u64)?,
        output_tokens: 0,
    })
}

fn listed_embed_cost(model: Model, usage: Option<Usage>) -> Bill {
    let (Some(usage), Billing::Metered(rates)) = (usage, model.billing()) else {
        return Bill::unknown();
    };
    let active = rates.for_input(usage.input_tokens);
    match crate::money::micro(usage.input_tokens, active.in_per_mtok()) {
        Ok(usd) if usd != Usd::ZERO => Bill::listed(usd),
        _ => Bill::unknown(),
    }
}

pub(crate) fn failed(fault: Fault) -> RequestFailed {
    RequestFailed {
        ending: classify(&fault),
        cost: FailCost::unknown(),
    }
}

fn classify(fault: &Fault) -> Ending {
    match fault {
        Fault::NoReply(NoReply::Hung | NoReply::Dropped) | Fault::ErrorObject => Ending::World,
        Fault::Garbled => Ending::Unreadable,
        Fault::NotSent(why) => Ending::Ours { why: *why, shut: false },
        Fault::Status { code, error_type, error_code } => {
            let kind = error_type.as_deref();
            let err_code = error_code.as_deref();
            match *code {
                // OpenAI reports quota/billing exhaustion as HTTP 429 with `insufficient_quota`.
                429 if err_code == Some("insufficient_quota") || kind == Some("insufficient_quota") => {
                    Ending::Ours { why: OurSide::ACCOUNT_OUT, shut: true }
                }
                429 | 408 | 500..=599 => Ending::World,
                401 => Ending::Ours { why: OurSide::KEY_REFUSED, shut: true },
                402 => Ending::Ours { why: OurSide::ACCOUNT_OUT, shut: true },
                403 => Ending::Ours { why: OurSide::ACCESS_REFUSED, shut: false },
                404 => Ending::Ours { why: OurSide::MODEL_GONE, shut: false },
                413 => Ending::TooBig,
                400 if err_code == Some("context_length_exceeded") => Ending::TooBig,
                400 => Ending::Ours { why: OurSide::REQUEST_REJECTED, shut: false },
                _ => Ending::Ours { why: OurSide::UNRECOGNISED_STATUS, shut: false },
            }
        }
    }
}

/// JSON Schema keywords rejected by OpenAI's direct `strict: true` structured output and tool
/// validator (HTTP 400). Rust `serde` deserialization and caller validation still enforce every
/// bound locally after decoding.
const UNSUPPORTED_SCHEMA_KEYWORDS: [&str; 19] = [
    "default",
    "format",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minItems",
    "maxItems",
    "uniqueItems",
    "contains",
    "minContains",
    "maxContains",
    "minProperties",
    "maxProperties",
    "patternProperties",
    "propertyNames",
    "unevaluatedProperties",
    "unevaluatedItems",
];

const SUBSCHEMA_SINGLE: [&str; 6] = ["items", "additionalProperties", "not", "if", "then", "else"];
const SUBSCHEMA_LIST: [&str; 4] = ["anyOf", "oneOf", "allOf", "prefixItems"];
const SUBSCHEMA_MAP: [&str; 3] = ["properties", "$defs", "definitions"];

/// Returns a copy of `schema` stripped of validation keywords and `$ref` siblings rejected by
/// OpenAI's direct `strict: true` compiler. Walks only JSON Schema subschema positions so object
/// property names (e.g. a field literally named `"default"` or `"format"`) are never removed.
pub(crate) fn sanitize_schema(schema: &Value) -> Value {
    let mut copy = schema.clone();
    sanitize_node(&mut copy);
    copy
}

fn sanitize_node(node: &mut Value) {
    let Value::Object(map) = node else { return };

    // OpenAI `strict: true` rejects `$ref` nodes with any sibling keyword (e.g. `description`
    // emitted by schemars 1.x for doc-commented enum/struct fields).
    if let Some(target) = map.remove("$ref") {
        map.clear();
        map.insert("$ref".to_owned(), target);
        return;
    }

    // Rewrite single-value `const` (emitted by internally-tagged serde enums) to `enum: [v]`.
    if !map.contains_key("enum") {
        if let Some(val) = map.remove("const") {
            map.insert("enum".to_owned(), Value::Array(vec![val]));
        }
    }

    for key in UNSUPPORTED_SCHEMA_KEYWORDS {
        map.remove(key);
    }

    for key in SUBSCHEMA_MAP {
        if let Some(Value::Object(entries)) = map.get_mut(key) {
            for sub in entries.values_mut() {
                sanitize_node(sub);
            }
        }
    }
    for key in SUBSCHEMA_SINGLE {
        if let Some(sub) = map.get_mut(key) {
            sanitize_node(sub);
        }
    }
    for key in SUBSCHEMA_LIST {
        if let Some(Value::Array(subs)) = map.get_mut(key) {
            for sub in subs {
                sanitize_node(sub);
            }
        }
    }
}

/// Reduces a non-2xx reply to status + short machine error tokens (`error.type`, `error.code`).
/// `error.message` and `error.param` are never kept.
fn read_failure(code: u16, bytes: &[u8]) -> Fault {
    let (error_type, error_code) = match serde_json::from_slice::<Value>(bytes) {
        Ok(body) => {
            let err = body.get("error");
            let error_type = err.and_then(|e| e.get("type")).and_then(Value::as_str).map(str::to_owned);
            let error_code = err.and_then(|e| e.get("code")).and_then(Value::as_str).map(str::to_owned);
            (error_type, error_code)
        }
        Err(_err) => (None, None),
    };
    tracing::warn!(
        name: "ai_client.openai_http_error",
        status = code,
        error_type = error_type.as_deref().unwrap_or("none"),
        error_code = error_code.as_deref().unwrap_or("none"),
    );
    Fault::Status { code, error_type, error_code }
}
