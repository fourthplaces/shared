//! Direct Anthropic Messages API adapter. Private: nothing here leaves the crate.
//! `classify` is the only place a status code or error field is read, and `failed` is the only place
//! what a failed request costs is decided. Direct replies state token usage (including prompt cache
//! creation and cache read tokens) rather than a dollar figure, so cost settles as `Bill::listed`
//! (`CallCost::at_price`) from `models.rs`'s single price table.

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
    Called, Ending, Finish, RequestFailed, Usage, WriteCall, WriteReply, Writer,
};

const DEFAULT_BASE_URL: &str = "https://api.anthropic.com/v1";
const ANTHROPIC_VERSION: &str = "2023-06-01";

/// What this vendor's failed request came to. Raw numbers and short machine `error.type` tokens
/// only; vendor error messages are never retained.
#[derive(Debug)]
pub(crate) enum Fault {
    NoReply(NoReply),
    Garbled,
    ErrorObject,
    Status {
        code: u16,
        error_type: Option<String>,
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
    api_key: HeaderValue,
    version: HeaderValue,
}

pub(crate) struct Anthropic {
    setup: Result<Transport, OurSide>,
    base_url: String,
}

impl Anthropic {
    pub(crate) fn new(key: &str, http: Http) -> Anthropic {
        let api_key = if key.trim().is_empty() {
            None
        } else {
            http::bare(key)
        };
        let setup = match (http, api_key) {
            (Http::Ready(client), Some(api_key)) => Ok(Transport {
                client,
                api_key,
                version: HeaderValue::from_static(ANTHROPIC_VERSION),
            }),
            (Http::Ready(_), None) => Err(OurSide::KEY_REFUSED),
            (Http::Broken, _) => Err(OurSide::NO_HTTP_CLIENT),
        };
        Anthropic {
            setup,
            base_url: DEFAULT_BASE_URL.to_owned(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_base_url(mut self, base_url: impl Into<String>) -> Anthropic {
        self.base_url = base_url.into().trim_end_matches('/').to_owned();
        self
    }

    fn messages_url(&self) -> String {
        format!("{}/messages", self.base_url)
    }

    async fn exchange(&self, model: Model, body: Vec<u8>) -> Result<WriteReply, Fault> {
        let transport = match &self.setup {
            Ok(t) => t,
            Err(why) => return Err(Fault::NotSent(*why)),
        };
        let url = self.messages_url();
        let headers = [
            ("x-api-key", transport.api_key.clone()),
            ("anthropic-version", transport.version.clone()),
        ];
        let (code, bytes) = http::post_headers(&transport.client, &url, &headers, body).await?;
        if (200..300).contains(&code) {
            read_reply(model, &bytes)
        } else {
            Err(read_failure(code, &bytes))
        }
    }
}

#[async_trait]
impl Writer for Anthropic {
    fn vendor_for(&self, _model: &Model) -> Vendor {
        Vendor::Anthropic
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

pub(crate) fn encode(call: &WriteCall) -> Result<Vec<u8>, OurSide> {
    let mut body = Map::new();
    let model_id = call.model.direct_slug().unwrap_or_else(|| call.model.slug());
    body.insert("model".to_owned(), json!(model_id));
    body.insert("max_tokens".to_owned(), json!(call.max_tokens));
    body.insert("system".to_owned(), json!(call.system));

    let mut messages: Vec<Value> = Vec::with_capacity(call.turns.len() + 2);
    let mut pending_tool_results: Vec<Value> = Vec::new();
    let flush_tool_results = |pending: &mut Vec<Value>, out: &mut Vec<Value>| {
        if !pending.is_empty() {
            out.push(json!({ "role": "user", "content": std::mem::take(pending) }));
        }
    };

    for (at, turn) in call.turns.iter().enumerate() {
        match turn {
            Turn::ToolResult { call_id, text } => {
                // Anthropic requires consecutive tool results to ride in a single `user` message
                // so messages strictly alternate user/assistant.
                pending_tool_results.push(json!({
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": text,
                }));
            }
            Turn::User { text } => {
                flush_tool_results(&mut pending_tool_results, &mut messages);
                messages.push(user_message(call, at, text));
            }
            Turn::Assistant { text, calls, .. } => {
                flush_tool_results(&mut pending_tool_results, &mut messages);
                messages.push(assistant_message(text, calls));
            }
        }
    }
    flush_tool_results(&mut pending_tool_results, &mut messages);

    if let Some(repair) = &call.repair {
        messages.push(json!({ "role": "assistant", "content": repair.reply }));
        messages.push(json!({ "role": "user", "content": layout::repair_ask(&repair.error) }));
    }
    body.insert("messages".to_owned(), Value::Array(messages));

    // Anthropic GA Structured Outputs (`output_config.format`): guarantees JSON adherence to the
    // strict schema inside the assistant text content block. Anthropic's grammar compiler rejects
    // numeric/array/object constraint keywords (`minimum`, `maximum`, `maxItems`, `minItems > 1`,
    // etc.) that `schemars` emits for Rust unsigned integers (`usize`/`u32`), so sanitize here on
    // the wire without altering `schema::sent` or `Prompt::digest()`.
    body.insert(
        "output_config".to_owned(),
        json!({
            "format": {
                "type": "json_schema",
                "schema": sanitize_schema(&call.schema),
            }
        }),
    );

    if let Some(tools) = &call.tools {
        let offered: Vec<Value> = tools
            .offered
            .iter()
            .map(|tool| {
                json!({
                    "name": tool.name,
                    "description": tool.description,
                    "input_schema": sanitize_schema(&tool.parameters),
                    "strict": true,
                })
            })
            .collect();
        body.insert("tools".to_owned(), Value::Array(offered));
        body.insert(
            "tool_choice".to_owned(),
            json!({ "type": if tools.callable { "auto" } else { "none" } }),
        );
    }

    // Extended thinking is deliberately omitted: Anthropic disables thinking by default, whereas
    // enabling it requires `budget_tokens >= 1024`, which fails with 400 on short-cap prompts.
    match serde_json::to_vec(&Value::Object(body)) {
        Ok(bytes) => Ok(bytes),
        Err(_err) => Err(OurSide::REQUEST_UNWRITABLE),
    }
}

fn user_message(call: &WriteCall, at: usize, text: &str) -> Value {
    match (&call.picture, &call.cached_prefix, at) {
        (Some(page), _, 0) if page.is_pdf() => json!({
            "role": "user",
            "content": [
                { "type": "text", "text": text },
                {
                    "type": "document",
                    "source": {
                        "type": "base64",
                        "media_type": page.media_type(),
                        "data": page.base64_data(),
                    }
                },
            ],
        }),
        (Some(image), _, 0) => json!({
            "role": "user",
            "content": [
                { "type": "text", "text": text },
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": image.media_type(),
                        "data": image.base64_data(),
                    }
                },
            ],
        }),
        (None, Some(prefix), 0) if !prefix.is_empty() => json!({
            "role": "user",
            "content": [
                { "type": "text", "text": prefix, "cache_control": { "type": "ephemeral" } },
                { "type": "text", "text": text },
            ],
        }),
        _ => json!({ "role": "user", "content": text }),
    }
}

/// JSON Schema keywords rejected by Anthropic's GA Structured Outputs and strict tool grammar
/// compiler (HTTP 400 `invalid_request_error`). Rust `serde` deserialization and caller validation
/// still enforce every bound locally after decoding.
const UNSUPPORTED_SCHEMA_KEYWORDS: [&str; 17] = [
    "default",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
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

/// String `format` values accepted by Anthropic's structured output grammar compiler.
const SUPPORTED_STRING_FORMATS: [&str; 10] = [
    "date-time",
    "time",
    "date",
    "duration",
    "email",
    "hostname",
    "uri",
    "ipv4",
    "ipv6",
    "uuid",
];

const SUBSCHEMA_SINGLE: [&str; 6] = ["items", "additionalProperties", "not", "if", "then", "else"];
const SUBSCHEMA_LIST: [&str; 4] = ["anyOf", "oneOf", "allOf", "prefixItems"];
const SUBSCHEMA_MAP: [&str; 3] = ["properties", "$defs", "definitions"];

/// Returns a copy of `schema` stripped of validation keywords Anthropic's strict grammar rejects.
/// Walks only JSON Schema subschema positions so object property names (e.g. a field literally
/// named `"minimum"` or `"maximum"`) are never removed.
pub(crate) fn sanitize_schema(schema: &Value) -> Value {
    let mut copy = schema.clone();
    sanitize_node(&mut copy);
    copy
}

fn node_allows_string(map: &Map<String, Value>) -> bool {
    match map.get("type") {
        Some(Value::String(kind)) => kind == "string",
        Some(Value::Array(kinds)) => kinds.iter().any(|k| k.as_str() == Some("string")),
        _ => false,
    }
}

fn sanitize_node(node: &mut Value) {
    let Value::Object(map) = node else { return };

    // Anthropic's grammar compiler rejects `$ref` nodes that carry sibling keywords such as
    // `description` or `default` (emitted by schemars 1.x for doc-commented enum/struct fields).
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

    // Anthropic accepts `minItems` ONLY for 0 or 1; larger values fail with HTTP 400.
    if let Some(min_items) = map.get("minItems") {
        if !matches!(min_items.as_u64(), Some(0 | 1)) {
            map.remove("minItems");
        }
    }

    // Strip non-string formats (such as schemars's `uint` / `uint32` / `int64` / `double`) and
    // any string format outside Anthropic's allowlist.
    if let Some(fmt) = map.get("format") {
        let keep = node_allows_string(map)
            && fmt.as_str().is_some_and(|f| SUPPORTED_STRING_FORMATS.contains(&f));
        if !keep {
            map.remove("format");
        }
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

fn assistant_message(text: &str, calls: &[Called]) -> Value {
    if calls.is_empty() {
        return json!({ "role": "assistant", "content": text });
    }
    let mut blocks: Vec<Value> = Vec::with_capacity(calls.len() + usize::from(!text.is_empty()));
    if !text.is_empty() {
        blocks.push(json!({ "type": "text", "text": text }));
    }
    for call in calls {
        let input = match serde_json::from_str::<Value>(&call.arguments) {
            Ok(obj @ Value::Object(_)) => obj,
            _ => json!({}),
        };
        blocks.push(json!({
            "type": "tool_use",
            "id": call.id,
            "name": call.name,
            "input": input,
        }));
    }
    json!({ "role": "assistant", "content": blocks })
}

pub(crate) fn read_reply(model: Model, bytes: &[u8]) -> Result<WriteReply, Fault> {
    let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(bytes) else {
        return Err(Fault::Garbled);
    };
    if root.get("type").and_then(Value::as_str) == Some("error") {
        return Err(Fault::ErrorObject);
    }
    let Some(blocks) = root.get("content").and_then(Value::as_array) else {
        return Err(if root.contains_key("error") { Fault::ErrorObject } else { Fault::Garbled });
    };

    let mut content = String::new();
    let mut calls = Vec::new();
    for block in blocks {
        let Some(kind) = block.get("type").and_then(Value::as_str) else {
            return Err(Fault::Garbled);
        };
        match kind {
            "text" => {
                let Some(text) = block.get("text").and_then(Value::as_str) else {
                    return Err(Fault::Garbled);
                };
                content.push_str(text);
            }
            "tool_use" => {
                let Some(id) = block.get("id").and_then(Value::as_str) else {
                    return Err(Fault::Garbled);
                };
                let Some(name) = block.get("name").and_then(Value::as_str) else {
                    return Err(Fault::Garbled);
                };
                let Some(input) = block.get("input") else {
                    return Err(Fault::Garbled);
                };
                calls.push(Called {
                    id: id.to_owned(),
                    name: name.to_owned(),
                    arguments: input.to_string(),
                });
            }
            // Thinking or server-side metadata blocks are ignored when reading the answer.
            _ => {}
        }
    }

    let stop_reason = root.get("stop_reason").and_then(Value::as_str);
    let vendor_refused = stop_reason == Some("refusal");
    let finish = match stop_reason {
        Some("end_turn" | "stop_sequence" | "refusal") => Finish::Stop,
        Some("max_tokens") => Finish::Length,
        _ => Finish::Other,
    };
    let served_as = root.get("model").and_then(Value::as_str).map(str::to_owned);
    let parsed_usage = read_usage(root.get("usage"));
    let usage = parsed_usage.map(|u| Usage {
        input_tokens: u.total_input_tokens(),
        output_tokens: u.output_tokens,
    });
    let cost = listed_cost(model, parsed_usage);
    Ok(WriteReply { served_as, content, finish, vendor_refused, cost, usage, calls })
}

#[derive(Clone, Copy)]
struct AnthropicUsage {
    input_tokens: u64,
    cache_creation_input_tokens: u64,
    cache_read_input_tokens: u64,
    output_tokens: u64,
}

impl AnthropicUsage {
    fn total_input_tokens(self) -> u64 {
        self.input_tokens
            .saturating_add(self.cache_creation_input_tokens)
            .saturating_add(self.cache_read_input_tokens)
    }
}

fn read_usage(usage: Option<&Value>) -> Option<AnthropicUsage> {
    let usage = usage?;
    Some(AnthropicUsage {
        input_tokens: usage.get("input_tokens").and_then(Value::as_u64)?,
        cache_creation_input_tokens: usage
            .get("cache_creation_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        cache_read_input_tokens: usage
            .get("cache_read_input_tokens")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        output_tokens: usage.get("output_tokens").and_then(Value::as_u64)?,
    })
}

/// Computes `Bill::listed` from Anthropic's reported token usage and `model`'s single rate table:
/// uncached input at 1.0x, ephemeral cache creation at 1.25x, cache read at 0.10x, output at 1.0x.
/// Integer arithmetic rounded UP once so we never under-bill.
fn listed_cost(model: Model, usage: Option<AnthropicUsage>) -> Bill {
    let (Some(usage), Billing::Metered(rates)) = (usage, model.billing()) else {
        return Bill::unknown();
    };
    let active = rates.for_input(usage.total_input_tokens());
    let in_rate = u128::from(active.in_per_mtok());
    let out_rate = u128::from(active.out_per_mtok());
    // Common denominator 20_000_000:
    //   uncached input = 20/20 (1.00x)
    //   cache write    = 25/20 (1.25x)
    //   cache read     =  2/20 (0.10x)
    //   output         = 20/20 (1.00x)
    let numerator = u128::from(usage.input_tokens)
        .saturating_mul(in_rate)
        .saturating_mul(20)
        .saturating_add(
            u128::from(usage.cache_creation_input_tokens)
                .saturating_mul(in_rate)
                .saturating_mul(25),
        )
        .saturating_add(
            u128::from(usage.cache_read_input_tokens)
                .saturating_mul(in_rate)
                .saturating_mul(2),
        )
        .saturating_add(
            u128::from(usage.output_tokens)
                .saturating_mul(out_rate)
                .saturating_mul(20),
        );
    let Ok(micro) = u64::try_from(numerator.div_ceil(20_000_000)) else {
        return Bill::unknown();
    };
    match Usd::from_micro_usd(micro) {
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
        Fault::Status { code, error_type } => {
            let kind = error_type.as_deref();
            match *code {
                // Anthropic uses 529 (`overloaded_error`) in addition to 429 and 5xx.
                429 | 408 | 500..=599 => Ending::World,
                401 => Ending::Ours { why: OurSide::KEY_REFUSED, shut: true },
                402 => Ending::Ours { why: OurSide::ACCOUNT_OUT, shut: true },
                403 if kind == Some("authentication_error") => {
                    Ending::Ours { why: OurSide::KEY_REFUSED, shut: true }
                }
                403 => Ending::Ours { why: OurSide::ACCESS_REFUSED, shut: false },
                404 => Ending::Ours { why: OurSide::MODEL_GONE, shut: false },
                413 => Ending::TooBig,
                400 => Ending::Ours { why: OurSide::REQUEST_REJECTED, shut: false },
                _ => Ending::Ours { why: OurSide::UNRECOGNISED_STATUS, shut: false },
            }
        }
    }
}

/// Maps a raw vendor error message into a closed static diagnostic category without retaining or
/// logging any vendor prose or user data.
fn classify_error_hint(message: Option<&str>) -> &'static str {
    let Some(msg) = message else { return "none" };
    let lower = msg.to_ascii_lowercase();
    if lower.contains("too complex") || lower.contains("grammar") && lower.contains("limit") {
        "schema_too_complex"
    } else if lower.contains("credit balance") || lower.contains("billing") {
        "credit_balance"
    } else if lower.contains("output_config") {
        "output_config"
    } else if lower.contains("schema") || lower.contains("$ref") || lower.contains("additionalproperties") {
        "schema_invalid"
    } else if lower.contains("model") {
        "model_invalid"
    } else if lower.contains("max_tokens") {
        "max_tokens"
    } else if lower.contains("thinking") {
        "thinking"
    } else if lower.contains("prompt is too long") || lower.contains("context") {
        "context_length"
    } else if lower.contains("rate limit") {
        "rate_limit"
    } else {
        "other"
    }
}

/// Reduces a non-2xx reply to status + short machine `error.type`. `error.message` is dropped
/// after mapping to a closed static `hint` category.
fn read_failure(code: u16, bytes: &[u8]) -> Fault {
    let (error_type, hint) = match serde_json::from_slice::<Value>(bytes) {
        Ok(body) => {
            let err = body.get("error");
            let error_type = err
                .and_then(|e| e.get("type"))
                .and_then(Value::as_str)
                .map(str::to_owned);
            let hint = classify_error_hint(err.and_then(|e| e.get("message")).and_then(Value::as_str));
            (error_type, hint)
        }
        Err(_err) => (None, "unparseable"),
    };
    tracing::warn!(
        name: "ai_client.anthropic_http_error",
        status = code,
        error_type = error_type.as_deref().unwrap_or("none"),
        hint,
    );
    Fault::Status { code, error_type }
}
