//! Direct Anthropic Messages API adapter. Private: nothing here leaves the crate.
//! `classify` is the only place a status code or error field is read, and `failed` is the only place
//! what a failed request costs is decided. Direct replies state token usage (including prompt cache
//! creation and cache read tokens) rather than a dollar figure, so cost settles as `Bill::listed`
//! (`CallCost::at_price`) from `models.rs`'s single price table.

use std::collections::HashMap;
use std::hash::{Hash, Hasher};
use std::sync::{Arc, Mutex};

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
const OUTPUT_TOOL_NAME: &str = "__ai_client_output";
const MAX_FALLBACK_CACHE_ENTRIES: usize = 256;

/// How a direct Anthropic request was encoded on the wire.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WireMode {
    /// Standard GA `output_config.format` strict grammar (primary path).
    StrictGrammar,
    /// Non-strict forced single-tool fallback (`__ai_client_output`) used automatically when
    /// Anthropic's grammar compiler rejects a schema as too large (`400 schema_too_complex`).
    OutputTool,
    /// Non-strict prompt-schema fallback used when caller tools are already present or when the
    /// target model rejects forced `tool_choice` (`400 tool_choice_unsupported`).
    PromptOnly,
}

impl WireMode {
    fn as_str(self) -> &'static str {
        match self {
            WireMode::StrictGrammar => "strict_grammar",
            WireMode::OutputTool => "output_tool",
            WireMode::PromptOnly => "prompt_only",
        }
    }
}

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
        hint: &'static str,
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
    /// Bounded cache of `(model, schema)` hashes that Anthropic's strict CFG grammar compiler
    /// rejected with HTTP 400 `schema_too_complex`, mapped to the non-strict fallback mode
    /// (`OutputTool` or `PromptOnly`) so subsequent calls skip straight to the working wire mode
    /// without paying extra 400 round-trips.
    grammar_fallback_cache: Mutex<HashMap<u64, WireMode>>,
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
            grammar_fallback_cache: Mutex::new(HashMap::new()),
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

    fn cached_grammar_fallback(&self, key: u64) -> Option<WireMode> {
        self.grammar_fallback_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&key)
            .copied()
    }

    fn record_grammar_fallback(&self, key: u64, mode: WireMode) {
        let mut cache = self
            .grammar_fallback_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if cache.len() >= MAX_FALLBACK_CACHE_ENTRIES && !cache.contains_key(&key) {
            cache.clear();
        }
        cache.insert(key, mode);
    }

    async fn send_grammar_fallback(
        &self,
        transport: &Transport,
        model: Model,
        body: &[u8],
        cache_key: Option<u64>,
        prefer_prompt_only: bool,
        log_fallback: bool,
    ) -> Option<Result<WriteReply, Fault>> {
        let (fallback_body, mode) = rewrite_without_strict_grammar(body, prefer_prompt_only)?;
        if let Some(key) = cache_key {
            self.record_grammar_fallback(key, mode);
        }
        if log_fallback {
            tracing::info!(
                name: "ai_client.anthropic_grammar_fallback",
                mode = mode.as_str(),
            );
        }
        let url = self.messages_url();
        let headers = [
            ("x-api-key", transport.api_key.clone()),
            ("anthropic-version", transport.version.clone()),
        ];
        let (fb_code, fb_bytes) =
            match http::post_headers(&transport.client, &url, &headers, fallback_body).await {
                Ok(resp) => resp,
                Err(err) => return Some(Err(err.into())),
            };
        if (200..300).contains(&fb_code) {
            return Some(read_reply_for_mode(model, &fb_bytes, mode));
        }

        let fb_fault = read_failure(fb_code, &fb_bytes);
        if mode == WireMode::OutputTool
            && matches!(
                fb_fault,
                Fault::Status {
                    code: 400,
                    hint: "tool_choice_unsupported",
                    ..
                }
            )
        {
            if let Some((prompt_body, prompt_mode)) = rewrite_without_strict_grammar(body, true) {
                if let Some(key) = cache_key {
                    self.record_grammar_fallback(key, prompt_mode);
                }
                tracing::info!(
                    name: "ai_client.anthropic_grammar_fallback",
                    mode = prompt_mode.as_str(),
                );
                let (p_code, p_bytes) =
                    match http::post_headers(&transport.client, &url, &headers, prompt_body).await {
                        Ok(resp) => resp,
                        Err(err) => return Some(Err(err.into())),
                    };
                return Some(if (200..300).contains(&p_code) {
                    read_reply_for_mode(model, &p_bytes, prompt_mode)
                } else {
                    Err(read_failure(p_code, &p_bytes))
                });
            }
        }
        Some(Err(fb_fault))
    }

    async fn exchange(&self, model: Model, body: Vec<u8>) -> Result<WriteReply, Fault> {
        let transport = match &self.setup {
            Ok(t) => t,
            Err(why) => return Err(Fault::NotSent(*why)),
        };

        let cache_key = grammar_cache_key(&body);
        if let Some(cached_mode) = cache_key.and_then(|key| self.cached_grammar_fallback(key)) {
            let prefer_prompt_only = cached_mode == WireMode::PromptOnly;
            if let Some(result) = self
                .send_grammar_fallback(
                    transport,
                    model,
                    &body,
                    cache_key,
                    prefer_prompt_only,
                    false,
                )
                .await
            {
                return result;
            }
        }

        let url = self.messages_url();
        let headers = [
            ("x-api-key", transport.api_key.clone()),
            ("anthropic-version", transport.version.clone()),
        ];
        let (code, bytes) =
            http::post_headers(&transport.client, &url, &headers, body.clone()).await?;
        if (200..300).contains(&code) {
            return read_reply_for_mode(model, &bytes, WireMode::StrictGrammar);
        }

        let fault = read_failure(code, &bytes);
        if matches!(
            fault,
            Fault::Status {
                code: 400,
                hint: "schema_too_complex",
                ..
            }
        ) {
            if let Some(result) = self
                .send_grammar_fallback(transport, model, &body, cache_key, false, true)
                .await
            {
                return result;
            }
        }
        Err(fault)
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

#[cfg(test)]
pub(crate) fn read_reply(model: Model, bytes: &[u8]) -> Result<WriteReply, Fault> {
    read_reply_for_mode(model, bytes, WireMode::StrictGrammar)
}

fn grammar_cache_key(body_bytes: &[u8]) -> Option<u64> {
    let Value::Object(obj) = serde_json::from_slice::<Value>(body_bytes).ok()? else {
        return None;
    };
    let output_config = obj.get("output_config");
    let tools = obj.get("tools");
    if output_config.is_none() && tools.is_none() {
        return None;
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    if let Some(model) = obj.get("model").and_then(Value::as_str) {
        model.hash(&mut hasher);
    }
    if let Some(oc) = output_config {
        oc.to_string().hash(&mut hasher);
    }
    if let Some(t) = tools {
        t.to_string().hash(&mut hasher);
    }
    Some(hasher.finish())
}

/// Rewrites an encoded Anthropic Messages request that exceeded the strict CFG grammar compiler's
/// size limit so it bypasses strict grammar compilation while `ai-client` still validates 100% of
/// the returned JSON locally against the declared schema:
/// - No caller tools and `!prefer_prompt_only`: replaces `output_config` with a single non-strict
///   forced tool (`__ai_client_output`) whose `input_schema` is the exact sanitized schema.
/// - Caller tools present, or `prefer_prompt_only` (for models such as `claude-sonnet-5-5` that
///   reject forced `tool_choice: { type: "tool" }`): drops `output_config` and `strict: true`
///   from tools, and appends the schema instruction to `system` so answers emit raw JSON.
fn rewrite_without_strict_grammar(
    body_bytes: &[u8],
    prefer_prompt_only: bool,
) -> Option<(Vec<u8>, WireMode)> {
    let Value::Object(mut obj) = serde_json::from_slice::<Value>(body_bytes).ok()? else {
        return None;
    };
    let output_schema = obj
        .remove("output_config")
        .and_then(|mut oc| oc.as_object_mut()?.remove("format"))
        .and_then(|mut fmt| fmt.as_object_mut()?.remove("schema"));

    let mut stripped_strict_tool = false;
    let has_caller_tools = match obj.get_mut("tools") {
        Some(Value::Array(tools)) if !tools.is_empty() => {
            for tool in tools.iter_mut() {
                if let Some(tmap) = tool.as_object_mut() {
                    if tmap.remove("strict").is_some() {
                        stripped_strict_tool = true;
                    }
                }
            }
            true
        }
        _ => false,
    };

    if !has_caller_tools && !prefer_prompt_only {
        let schema = output_schema?;
        obj.insert(
            "tools".to_owned(),
            json!([{
                "name": OUTPUT_TOOL_NAME,
                "description": "Return the structured JSON response matching this schema.",
                "input_schema": schema,
            }]),
        );
        obj.insert(
            "tool_choice".to_owned(),
            json!({ "type": "tool", "name": OUTPUT_TOOL_NAME }),
        );
        let bytes = serde_json::to_vec(&Value::Object(obj)).ok()?;
        return Some((bytes, WireMode::OutputTool));
    }

    if output_schema.is_none() && !stripped_strict_tool {
        return None;
    }
    if let Some(schema) = output_schema {
        let instruction = if has_caller_tools {
            format!(
                "\n\nWhen giving your final response without calling a tool, reply with ONLY a single raw JSON object (no markdown code fences or prose) matching this JSON Schema:\n{schema}"
            )
        } else {
            format!(
                "\n\nReply with ONLY a single raw JSON object (no markdown code fences or prose) matching this JSON Schema:\n{schema}"
            )
        };
        match obj.get_mut("system") {
            Some(Value::String(sys)) => sys.push_str(&instruction),
            _ => {
                obj.insert("system".to_owned(), Value::String(instruction));
            }
        }
    }
    let bytes = serde_json::to_vec(&Value::Object(obj)).ok()?;
    Some((bytes, WireMode::PromptOnly))
}

fn strip_json_fence(text: &str) -> String {
    let trimmed = text.trim();
    let Some(rest) = trimmed.strip_prefix("```") else {
        return text.to_owned();
    };
    let Some(after_lang) = rest.find('\n').and_then(|nl| rest.get(nl + 1..)) else {
        return text.to_owned();
    };
    let Some(inner) = after_lang.strip_suffix("```") else {
        return text.to_owned();
    };
    inner.trim().to_owned()
}

fn read_reply_for_mode(model: Model, bytes: &[u8], mode: WireMode) -> Result<WriteReply, Fault> {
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
    let mut matched_output_tool = false;
    for block in blocks {
        let Some(kind) = block.get("type").and_then(Value::as_str) else {
            return Err(Fault::Garbled);
        };
        match kind {
            "text" => {
                let Some(text) = block.get("text").and_then(Value::as_str) else {
                    return Err(Fault::Garbled);
                };
                if !matched_output_tool {
                    content.push_str(text);
                }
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
                if mode == WireMode::OutputTool && name == OUTPUT_TOOL_NAME {
                    content = input.to_string();
                    matched_output_tool = true;
                } else {
                    calls.push(Called {
                        id: id.to_owned(),
                        name: name.to_owned(),
                        arguments: input.to_string(),
                    });
                }
            }
            // Thinking or server-side metadata blocks are ignored when reading the answer.
            _ => {}
        }
    }

    if mode == WireMode::PromptOnly && calls.is_empty() {
        content = strip_json_fence(&content);
    }

    let stop_reason = root.get("stop_reason").and_then(Value::as_str);
    let vendor_refused = stop_reason == Some("refusal");
    let finish = match stop_reason {
        Some("end_turn" | "stop_sequence" | "refusal") => Finish::Stop,
        Some("tool_use") if matched_output_tool => Finish::Stop,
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
        Fault::Status { code, error_type, .. } => {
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
    if lower.contains("too complex") || lower.contains("too large") || lower.contains("grammar") {
        "schema_too_complex"
    } else if lower.contains("credit balance") || lower.contains("billing") {
        "credit_balance"
    } else if lower.contains("output_config") {
        "output_config"
    } else if lower.contains("schema") || lower.contains("$ref") || lower.contains("additionalproperties") {
        "schema_invalid"
    } else if lower.contains("tool_choice") {
        "tool_choice_unsupported"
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
    Fault::Status { code, error_type, hint }
}
