//! End-to-end mock-HTTP tests (local axum servers on `127.0.0.1:0`) and unit tests for direct
//! OpenAI and Anthropic routing, billing settlement, prompt caching, fallback to OpenRouter,
//! error classification, per-vendor windows, timeouts, and key redaction.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "tests assert by panicking"
)]

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use axum::{Json, Router as AxumRouter};
use budget::fakes::FakeLedger;
use budget::ledger::{Charge, Reads};
use budget::Usd;
use bytes::Bytes;
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::net::TcpListener;

use crate::anthropic::Anthropic;
use crate::answer::{EmbedReason, OurSide, Reason};
use crate::cached::Cached;
use crate::chat::{ChatOptions, ChatPrompt, History};
use crate::fakes::InMemoryHistory;
use crate::http::Http;
use crate::models::{GiveUp, HAIKU_5_5, LUNA, MERCURY_2_5, SONNET_5_5, TEXT_EMBEDDING_3_SMALL};
use crate::openai::OpenAi;
use crate::openrouter::OpenRouter;
use crate::picture::{ImageFormat, Picture};
use crate::prompt::Prompt;
use crate::router::Router;
use crate::tool::{Tool, ToolDefinition, ToolFailed};
use crate::{AiClient, Keys};

#[derive(Serialize, JsonSchema)]
struct Ask {
    question: String,
}

#[derive(Serialize, JsonSchema)]
struct SharedContext {
    corpus: String,
}

#[derive(Debug, Deserialize, JsonSchema, PartialEq, Eq)]
struct Answer {
    word: String,
}

static LUNA_PROMPT: Prompt<Ask, Answer> = Prompt::new("direct-luna", "Answer one word.", &[LUNA], 256);
static HAIKU_PROMPT: Prompt<Ask, Answer> = Prompt::new("direct-haiku", "Answer one word.", &[HAIKU_5_5], 256);
static MERCURY_PROMPT: Prompt<Ask, Answer> = Prompt::new("direct-mercury", "Answer one word.", &[MERCURY_2_5], 256);
static LUNA_THEN_HAIKU: Prompt<Ask, Answer> = Prompt::new("direct-fallback", "Answer one word.", &[LUNA, HAIKU_5_5], 256);
static CACHED_HAIKU: Prompt<Cached<SharedContext, Ask>, Answer> =
    Prompt::new("direct-cached-haiku", "Answer one word.", &[HAIKU_5_5], 256);
static CACHED_LUNA: Prompt<Cached<SharedContext, Ask>, Answer> =
    Prompt::new("direct-cached-luna", "Answer one word.", &[LUNA], 256);
static PICTURE_HAIKU: Prompt<Picture, Answer> =
    Prompt::new("direct-picture-haiku", "Read the page.", &[HAIKU_5_5], 256);
static FAST_LUNA: Prompt<Ask, Answer> = Prompt::new("direct-fast-luna", "Answer one word.", &[LUNA], 256)
    .give_up_after(GiveUp::measured(1, "direct timeout test"));
static FAST_HAIKU: Prompt<Ask, Answer> = Prompt::new("direct-fast-haiku", "Answer one word.", &[HAIKU_5_5], 256)
    .give_up_after(GiveUp::measured(1, "direct timeout test"));

#[derive(Clone, Debug)]
struct CapturedRequest {
    path: String,
    auth: Option<String>,
    x_api_key: Option<String>,
    anthropic_version: Option<String>,
    body: Value,
}

struct MockStep {
    delay: Duration,
    status: StatusCode,
    body: Value,
}

impl MockStep {
    fn ok(body: Value) -> MockStep {
        MockStep { delay: Duration::ZERO, status: StatusCode::OK, body }
    }

    fn status(status: StatusCode, body: Value) -> MockStep {
        MockStep { delay: Duration::ZERO, status, body }
    }

    fn slow(delay: Duration, body: Value) -> MockStep {
        MockStep { delay, status: StatusCode::OK, body }
    }
}

#[derive(Clone)]
struct MockState {
    captured: Arc<Mutex<Vec<CapturedRequest>>>,
    steps: Arc<Mutex<VecDeque<MockStep>>>,
}

impl MockState {
    fn new(steps: impl IntoIterator<Item = MockStep>) -> MockState {
        MockState {
            captured: Arc::new(Mutex::new(Vec::new())),
            steps: Arc::new(Mutex::new(steps.into_iter().collect())),
        }
    }

    fn requests(&self) -> Vec<CapturedRequest> {
        self.captured.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }
}

async fn handle_mock(
    path: &'static str,
    State(state): State<MockState>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> (StatusCode, Json<Value>) {
    let header = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
    };
    state
        .captured
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .push(CapturedRequest {
            path: path.to_owned(),
            auth: header("authorization"),
            x_api_key: header("x-api-key"),
            anthropic_version: header("anthropic-version"),
            body,
        });
    let step = state
        .steps
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .pop_front()
        .unwrap_or_else(|| panic!("mock server at {path} received unexpected extra request"));
    if !step.delay.is_zero() {
        tokio::time::sleep(step.delay).await;
    }
    (step.status, Json(step.body))
}

struct MockServer {
    base_url: String,
    state: MockState,
    _task: tokio::task::JoinHandle<()>,
}

impl MockServer {
    async fn start(steps: impl IntoIterator<Item = MockStep>) -> MockServer {
        let state = MockState::new(steps);
        let app = AxumRouter::new()
            .route(
                "/v1/chat/completions",
                post(|st, h, b| handle_mock("/v1/chat/completions", st, h, b)),
            )
            .route(
                "/v1/embeddings",
                post(|st, h, b| handle_mock("/v1/embeddings", st, h, b)),
            )
            .route(
                "/v1/messages",
                post(|st, h, b| handle_mock("/v1/messages", st, h, b)),
            )
            .with_state(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind loopback");
        let addr = listener.local_addr().expect("local addr");
        let task = tokio::spawn(async move {
            drop(axum::serve(listener, app).await);
        });
        MockServer {
            base_url: format!("http://{addr}/v1"),
            state,
            _task: task,
        }
    }

    fn requests(&self) -> Vec<CapturedRequest> {
        self.state.requests()
    }
}

fn test_client(
    openrouter: (&str, Option<&str>),
    openai: Option<(&str, &str)>,
    anthropic: Option<(&str, &str)>,
) -> AiClient {
    let http = Http::build();
    let or = OpenRouter::new(openrouter.1, http.clone()).with_base_url(openrouter.0);
    let oai = openai.map(|(url, key)| OpenAi::new(key, http.clone()).with_base_url(url));
    let ant = anthropic.map(|(url, key)| Anthropic::new(key, http.clone()).with_base_url(url));
    let router = Router::with_test_adapters(or, oai, ant, http);
    AiClient::with_test_router(router, Clock::manual(Time::UNIX_EPOCH).0)
}

fn openai_chat_ok(model: &str, word: &str, prompt_tokens: u64, cached_tokens: u64, completion_tokens: u64) -> Value {
    json!({
        "id": "chatcmpl-test",
        "object": "chat.completion",
        "model": model,
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": json!({ "answer": { "word": word }, "declined": null }).to_string(),
                "refusal": null
            },
            "finish_reason": "stop"
        }],
        "usage": {
            "prompt_tokens": prompt_tokens,
            "completion_tokens": completion_tokens,
            "total_tokens": prompt_tokens + completion_tokens,
            "prompt_tokens_details": {
                "cached_tokens": cached_tokens
            }
        }
    })
}

fn anthropic_msg_ok(
    model: &str,
    word: &str,
    input_tokens: u64,
    cache_creation: u64,
    cache_read: u64,
    output_tokens: u64,
) -> Value {
    json!({
        "id": "msg_test",
        "type": "message",
        "role": "assistant",
        "model": model,
        "content": [{
            "type": "text",
            "text": json!({ "answer": { "word": word }, "declined": null }).to_string()
        }],
        "stop_reason": "end_turn",
        "usage": {
            "input_tokens": input_tokens,
            "cache_creation_input_tokens": cache_creation,
            "cache_read_input_tokens": cache_read,
            "output_tokens": output_tokens
        }
    })
}

fn openrouter_chat_ok(model: &str, word: &str, cost_dollars: f64) -> Value {
    json!({
        "id": "gen-test",
        "model": model,
        "choices": [{
            "finish_reason": "stop",
            "message": {
                "role": "assistant",
                "content": json!({ "answer": { "word": word }, "declined": null }).to_string(),
                "refusal": null
            }
        }],
        "usage": {
            "prompt_tokens": 100,
            "completion_tokens": 20,
            "cost": cost_dollars
        }
    })
}

// ------------------------------------------------------------------------------------------------
// 1. Direct OpenAI routing (json + cached + embed) + exact token usage & billing settlement
// ------------------------------------------------------------------------------------------------

#[tokio::test]
async fn direct_openai_json_and_embed_route_directly_and_settle_listed_cost() {
    let openrouter = MockServer::start([]).await;
    let openai = MockServer::start([
        // 1. Plain json call returning dated snapshot `gpt-6-luna-2026-09-01`
        MockStep::ok(openai_chat_ok("gpt-6-luna-2026-09-01", "direct", 1_000, 0, 200)),
        // 2. Cached json call with 1,000 cached prompt tokens out of 2,000
        MockStep::ok(openai_chat_ok("gpt-6-luna", "cached", 2_000, 1_000, 100)),
        // 3. Embeddings call with out-of-order indices
        MockStep::ok(json!({
            "object": "list",
            "model": "text-embedding-3-small",
            "data": [
                { "object": "embedding", "index": 1, "embedding": [0.5, 0.25] },
                { "object": "embedding", "index": 0, "embedding": [0.1, 0.2] }
            ],
            "usage": { "prompt_tokens": 500, "total_tokens": 500 }
        })),
    ])
    .await;

    let ai = test_client(
        (&openrouter.base_url, Some("sk-or-unused")),
        Some((&openai.base_url, "sk-openai-secret")),
        None,
    );
    let ledger = FakeLedger::open();
    let spend = ledger.paying();

    // 1. Plain json -> direct OpenAI
    let ans = ai
        .json(&LUNA_PROMPT, &Ask { question: "hi".into() }, &spend)
        .await
        .expect("direct openai json");
    assert_eq!(ans.answer, Answer { word: "direct".into() });
    assert_eq!(ans.answered_by, LUNA);
    assert_eq!(ans.receipts.len(), 1);

    // 2. Cached json -> direct OpenAI (no `cache_control` key sent)
    let cached_ans = ai
        .json(
            &CACHED_LUNA,
            &Cached::new(
                SharedContext { corpus: "shared docs".into() },
                Ask { question: "hi".into() },
            ),
            &spend,
        )
        .await
        .expect("direct openai cached json");
    assert_eq!(cached_ans.answer, Answer { word: "cached".into() });

    // 3. Embed -> direct OpenAI
    let emb = ai
        .embed(&TEXT_EMBEDDING_3_SMALL, &["first", "second"], &spend)
        .await
        .expect("direct openai embed");
    assert_eq!(emb.answer.into_rows(), vec![vec![0.1, 0.2], vec![0.5, 0.25]]);

    // OpenRouter must not have been touched at all.
    assert!(openrouter.requests().is_empty(), "OpenRouter must receive zero requests");

    let reqs = openai.requests();
    assert_eq!(reqs.len(), 3);

    // Check plain chat request wire format
    assert_eq!(reqs[0].path, "/v1/chat/completions");
    assert_eq!(reqs[0].auth.as_deref(), Some("Bearer sk-openai-secret"));
    assert_eq!(reqs[0].body["model"], json!("gpt-6-luna"));
    assert_eq!(reqs[0].body["max_completion_tokens"], json!(256));
    assert_eq!(reqs[0].body["reasoning_effort"], json!("none"));
    assert_eq!(reqs[0].body["store"], json!(false));
    assert_eq!(reqs[0].body["stream"], json!(false));
    assert_eq!(reqs[0].body["response_format"]["type"], json!("json_schema"));
    assert_eq!(reqs[0].body["response_format"]["json_schema"]["strict"], json!(true));
    assert!(reqs[0].body.get("provider").is_none());
    assert!(reqs[0].body.get("max_tokens").is_none());

    // Check cached chat request: two plain text blocks, NO `cache_control`
    assert_eq!(reqs[1].body["messages"][1]["content"][0]["type"], json!("text"));
    assert!(reqs[1].body["messages"][1]["content"][0].get("cache_control").is_none());
    assert_eq!(reqs[1].body["messages"][1]["content"][1]["type"], json!("text"));

    // Check embed request wire format
    assert_eq!(reqs[2].path, "/v1/embeddings");
    assert_eq!(reqs[2].auth.as_deref(), Some("Bearer sk-openai-secret"));
    assert_eq!(reqs[2].body["model"], json!("text-embedding-3-small"));
    assert_eq!(reqs[2].body["input"], json!(["first", "second"]));
    assert_eq!(reqs[2].body["encoding_format"], json!("float"));
    assert!(reqs[2].body.get("provider").is_none());

    // Exact billing settlement checks (all `Bill::listed` => `Charge::Stated`):
    // 1) LUNA plain: 1000 * 200_000 / 1M + 200 * 1_000_000 / 1M = 200 + 200 = 400 micro-USD
    // 2) LUNA cached: (1000 * 200_000 * 2 + 1000 * 200_000 + 100 * 1_000_000 * 2) / 2M = 400 micro-USD
    // 3) EMBED: 500 * 20_000 / 1M = 10 micro-USD
    let rows = ledger.reservations();
    assert_eq!(rows.len(), 3);
    let ids = [ans.receipts[0].id(), cached_ans.receipts[0].id(), emb.receipts[0].id()];
    let row_for = |id| rows.iter().find(|r| r.id == id).expect("reservation for receipt");
    assert_eq!(row_for(ids[0]).charged, Some(Usd::from_micro_usd(400).unwrap()));
    assert_eq!(row_for(ids[1]).charged, Some(Usd::from_micro_usd(400).unwrap()));
    assert_eq!(row_for(ids[2]).charged, Some(Usd::from_micro_usd(10).unwrap()));

    let charges = ledger.cost_of(&ids).await.unwrap();
    assert_eq!(charges[0], Some(Charge::Stated(Usd::from_micro_usd(400).unwrap())));
    assert_eq!(charges[1], Some(Charge::Stated(Usd::from_micro_usd(400).unwrap())));
    assert_eq!(charges[2], Some(Charge::Stated(Usd::from_micro_usd(10).unwrap())));

    // Confirm direct provider replies book `CallCost::at_price` (listed), never `CallCost::stated`.
    let wire = openai_chat_ok("gpt-6-luna", "direct", 1_000, 0, 200).to_string();
    let reply = crate::openai::read_reply(LUNA, wire.as_bytes()).expect("read openai");
    let expected = Usd::from_micro_usd(400).unwrap();
    assert_eq!(reply.cost.call(), budget::CallCost::at_price(budget::Price::new(expected).unwrap()));
    assert_ne!(reply.cost.call(), budget::CallCost::stated(expected));
}

// ------------------------------------------------------------------------------------------------
// 2. Direct Anthropic routing (json + cache_control + system/user + picture + chat tools + refusal)
// ------------------------------------------------------------------------------------------------

#[tokio::test]
async fn direct_anthropic_cached_json_settles_cache_write_and_cache_read_rates() {
    let openrouter = MockServer::start([]).await;
    let anthropic = MockServer::start([
        // Call 1: cache write (100 uncached + 1,000 cache creation @ 1.25x + 200 out)
        MockStep::ok(anthropic_msg_ok("claude-haiku-5-5-20260901", "warm", 100, 1_000, 0, 200)),
        // Call 2: cache read (100 uncached + 1,000 cache read @ 0.10x + 200 out)
        MockStep::ok(anthropic_msg_ok("claude-haiku-5-5", "hit", 100, 0, 1_000, 200)),
    ])
    .await;

    let ai = test_client(
        (&openrouter.base_url, Some("sk-or-unused")),
        None,
        Some((&anthropic.base_url, "sk-ant-secret")),
    );
    let ledger = FakeLedger::open();
    let spend = ledger.paying();

    let input = Cached::new(
        SharedContext { corpus: "Long shared corpus.".into() },
        Ask { question: "What?".into() },
    );

    let first = ai.json(&CACHED_HAIKU, &input, &spend).await.expect("cache write call");
    assert_eq!(first.answer, Answer { word: "warm".into() });
    assert_eq!(first.answered_by, HAIKU_5_5);

    let second = ai.json(&CACHED_HAIKU, &input, &spend).await.expect("cache read call");
    assert_eq!(second.answer, Answer { word: "hit".into() });

    assert!(openrouter.requests().is_empty(), "OpenRouter must receive zero requests");

    let reqs = anthropic.requests();
    assert_eq!(reqs.len(), 2);
    assert_eq!(reqs[0].path, "/v1/messages");
    assert_eq!(reqs[0].x_api_key.as_deref(), Some("sk-ant-secret"));
    assert_eq!(reqs[0].anthropic_version.as_deref(), Some("2023-06-01"));
    assert!(reqs[0].auth.is_none(), "Anthropic uses x-api-key, never Authorization");

    // Verify Messages API body shape
    assert_eq!(reqs[0].body["model"], json!("claude-haiku-5-5"));
    assert_eq!(reqs[0].body["max_tokens"], json!(256));
    assert!(reqs[0].body["system"].as_str().is_some_and(|s| s.contains("Answer one word.")));
    assert_eq!(reqs[0].body["messages"].as_array().map(Vec::len), Some(1));
    assert_eq!(reqs[0].body["messages"][0]["role"], json!("user"));
    assert_eq!(reqs[0].body["messages"][0]["content"][0]["type"], json!("text"));
    assert_eq!(
        reqs[0].body["messages"][0]["content"][0]["cache_control"],
        json!({ "type": "ephemeral" })
    );
    assert_eq!(reqs[0].body["messages"][0]["content"][1]["type"], json!("text"));
    assert!(reqs[0].body["messages"][0]["content"][1].get("cache_control").is_none());
    assert_eq!(reqs[0].body["output_config"]["format"]["type"], json!("json_schema"));
    assert!(reqs[0].body["output_config"]["format"]["schema"].is_object());
    assert!(reqs[0].body.get("response_format").is_none());
    assert!(reqs[0].body.get("provider").is_none());
    assert!(reqs[0].body.get("thinking").is_none());

    // Exact Anthropic billing settlement on HAIKU_5_5 (110_000 in / 550_000 out per Mtok):
    // Call 1 (cache write): ((100*110k*20) + (1000*110k*25) + (200*550k*20)).div_ceil(20M) = 259 micro-USD
    // Call 2 (cache read):  ((100*110k*20) + (1000*110k*2)  + (200*550k*20)).div_ceil(20M) = 132 micro-USD
    let rows = ledger.reservations();
    assert_eq!(rows.len(), 2);
    let r1 = rows.iter().find(|r| r.id == first.receipts[0].id()).expect("first receipt");
    let r2 = rows.iter().find(|r| r.id == second.receipts[0].id()).expect("second receipt");
    assert_eq!(r1.charged, Some(Usd::from_micro_usd(259).unwrap()));
    assert_eq!(r2.charged, Some(Usd::from_micro_usd(132).unwrap()));
    assert!(r2.charged < r1.charged, "cache read must settle cheaper than cache write");

    // Verify Anthropic usage sums uncached + cache_creation + cache_read and books `CallCost::at_price`.
    let write_wire = anthropic_msg_ok("claude-haiku-5-5", "warm", 100, 1_000, 0, 200).to_string();
    let parsed = crate::anthropic::read_reply(HAIKU_5_5, write_wire.as_bytes()).expect("read anthropic");
    assert_eq!(parsed.usage, Some(crate::vendor::Usage { input_tokens: 1_100, output_tokens: 200 }));
    let expected = Usd::from_micro_usd(259).unwrap();
    assert_eq!(parsed.cost.call(), budget::CallCost::at_price(budget::Price::new(expected).unwrap()));
    assert_ne!(parsed.cost.call(), budget::CallCost::stated(expected));
}

#[tokio::test]
async fn direct_anthropic_picture_refusal_and_multi_tool_chat_preserve_wire_contracts() {
    let openrouter = MockServer::start([]).await;
    let anthropic = MockServer::start([
        // 1. PDF picture read
        MockStep::ok(anthropic_msg_ok("claude-haiku-5-5", "pdf", 500, 0, 0, 50)),
        // 2. PNG picture read returning native `stop_reason: "refusal"`
        MockStep::ok(json!({
            "id": "msg_refusal",
            "type": "message",
            "role": "assistant",
            "model": "claude-haiku-5-5",
            "content": [{ "type": "text", "text": "" }],
            "stop_reason": "refusal",
            "usage": { "input_tokens": 400, "output_tokens": 10 }
        })),
        // 3. Chat turn 1: assistant invokes 2 tools at once
        MockStep::ok(json!({
            "id": "msg_tools",
            "type": "message",
            "role": "assistant",
            "model": "claude-haiku-5-5",
            "content": [
                { "type": "tool_use", "id": "toolu_1", "name": "echo", "input": { "text": "a" } },
                { "type": "tool_use", "id": "toolu_2", "name": "echo", "input": { "text": "b" } }
            ],
            "stop_reason": "tool_use",
            "usage": { "input_tokens": 200, "output_tokens": 40 }
        })),
        // 4. Chat turn 2: final structured JSON answer
        MockStep::ok(anthropic_msg_ok("claude-haiku-5-5", "ab", 350, 0, 0, 20)),
    ])
    .await;

    let ai = test_client(
        (&openrouter.base_url, None),
        None,
        Some((&anthropic.base_url, "sk-ant-secret")),
    );
    let ledger = FakeLedger::open();
    let spend = ledger.paying();

    // 1. PDF document block
    let pdf = Picture::pdf_page(Bytes::from_static(b"%PDF-1.4 test"));
    let ans = ai.json(&PICTURE_HAIKU, &pdf, &spend).await.expect("pdf read");
    assert_eq!(ans.answer, Answer { word: "pdf".into() });

    // 2. Image block + native refusal stop_reason -> Reason::Declined
    let png = Picture::image(ImageFormat::Png, Bytes::from_static(b"\x89PNG"));
    let declined = ai.json(&PICTURE_HAIKU, &png, &spend).await.expect_err("refusal declines");
    assert!(matches!(declined.reason, Reason::Declined(_)));

    // 3. Multi-tool chat groups consecutive tool results into ONE user message
    #[derive(Deserialize, JsonSchema)]
    struct EchoArgs {
        text: String,
    }
    struct EchoTool;
    impl Tool for EchoTool {
        type Arguments = EchoArgs;
        type Output = String;
        fn definition(&self) -> ToolDefinition<EchoArgs> {
            ToolDefinition::new("echo", "Echo back text.")
        }
        async fn execute(&self, args: EchoArgs, _call_number: usize) -> Result<String, ToolFailed> {
            Ok(args.text)
        }
    }
    static CHAT_HAIKU: ChatPrompt<Ask, Answer> = Prompt::new("ant-chat", "Use tools.", &[HAIKU_5_5], 256)
        .with_chat(ChatOptions { max_requests: 3, largest_history: 40_000 });
    let history = InMemoryHistory::new();
    let opening = CHAT_HAIKU.opening(&Ask { question: "echo twice".into() }).unwrap();
    history.append(0, &opening).await.unwrap();

    let chatted = ai.chat(&CHAT_HAIKU, &history, &spend).tool(EchoTool).await.expect("chat succeeds");
    assert_eq!(chatted.answer, Answer { word: "ab".into() });

    let reqs = anthropic.requests();
    assert_eq!(reqs.len(), 4);
    assert_eq!(reqs[0].body["messages"][0]["content"][1]["type"], json!("document"));
    assert_eq!(reqs[0].body["messages"][0]["content"][1]["source"]["media_type"], json!("application/pdf"));
    assert_eq!(reqs[1].body["messages"][0]["content"][1]["type"], json!("image"));
    assert_eq!(reqs[1].body["messages"][0]["content"][1]["source"]["media_type"], json!("image/png"));

    // Chat turn 2 must send 3 strictly alternating messages: user, assistant (2 tool_use), user (2 tool_result)
    let msgs = reqs[3].body["messages"].as_array().expect("messages array");
    assert_eq!(msgs.len(), 3);
    assert_eq!(msgs[0]["role"], json!("user"));
    assert_eq!(msgs[1]["role"], json!("assistant"));
    assert_eq!(msgs[1]["content"].as_array().map(Vec::len), Some(2));
    assert_eq!(msgs[2]["role"], json!("user"));
    let results = msgs[2]["content"].as_array().expect("grouped tool_results");
    assert_eq!(results.len(), 2);
    assert_eq!(results[0]["type"], json!("tool_result"));
    assert_eq!(results[0]["tool_use_id"], json!("toolu_1"));
    assert_eq!(results[1]["type"], json!("tool_result"));
    assert_eq!(results[1]["tool_use_id"], json!("toolu_2"));
}

// ------------------------------------------------------------------------------------------------
// 3. Seamless fallback to OpenRouter when direct key is absent (and partial direct configs)
// ------------------------------------------------------------------------------------------------

#[tokio::test]
async fn absent_direct_keys_fall_back_seamlessly_to_openrouter() {
    let openrouter = MockServer::start([
        MockStep::ok(openrouter_chat_ok("openai/gpt-6-luna", "via-or-luna", 0.00012)),
        MockStep::ok(openrouter_chat_ok("anthropic/claude-haiku-5.5", "via-or-haiku", 0.00009)),
        MockStep::ok(json!({
            "object": "list",
            "model": "text-embedding-3-small",
            "data": [{ "index": 0, "embedding": [1.0, 2.0] }],
            "usage": { "prompt_tokens": 4, "total_tokens": 4, "cost": 0.00001 }
        })),
    ])
    .await;

    let ai = test_client((&openrouter.base_url, Some("sk-or-only")), None, None);
    let ledger = FakeLedger::open();
    let spend = ledger.paying();

    let a1 = ai.json(&LUNA_PROMPT, &Ask { question: "q".into() }, &spend).await.expect("luna via or");
    assert_eq!(a1.answer.word, "via-or-luna");
    let a2 = ai.json(&HAIKU_PROMPT, &Ask { question: "q".into() }, &spend).await.expect("haiku via or");
    assert_eq!(a2.answer.word, "via-or-haiku");
    let emb = ai.embed(&TEXT_EMBEDDING_3_SMALL, &["hello"], &spend).await.expect("embed via or");
    assert_eq!(emb.answer.into_rows(), vec![vec![1.0, 2.0]]);

    let reqs = openrouter.requests();
    assert_eq!(reqs.len(), 3);
    assert_eq!(reqs[0].body["model"], json!("openai/gpt-6-luna"));
    assert_eq!(reqs[0].body["provider"]["data_collection"], json!("deny"));
    assert_eq!(reqs[1].body["model"], json!("anthropic/claude-haiku-5.5"));
    assert_eq!(reqs[2].body["model"], json!("openai/text-embedding-3-small"));

    // OpenRouter bills the exact provider-stated dollar figure (0.00012 USD = 120 micro-USD).
    let charges = ledger.cost_of(&[a1.receipts[0].id()]).await.unwrap();
    assert_eq!(charges[0], Some(Charge::Stated(Usd::from_micro_usd(120).unwrap())));
}

#[tokio::test]
async fn partial_direct_config_routes_only_configured_maker_directly() {
    let openrouter = MockServer::start([
        MockStep::ok(openrouter_chat_ok("anthropic/claude-haiku-5.5", "or-haiku", 0.0001)),
        MockStep::ok(openrouter_chat_ok("inception/mercury-2.5", "or-mercury", 0.00005)),
    ])
    .await;
    let openai = MockServer::start([
        MockStep::ok(openai_chat_ok("gpt-6-luna", "direct-luna", 100, 0, 10)),
    ])
    .await;

    let ai = test_client(
        (&openrouter.base_url, Some("sk-or-key")),
        Some((&openai.base_url, "sk-openai-key")),
        None,
    );
    let spend = FakeLedger::open().paying();

    assert_eq!(
        ai.json(&LUNA_PROMPT, &Ask { question: "1".into() }, &spend).await.unwrap().answer.word,
        "direct-luna"
    );
    assert_eq!(
        ai.json(&HAIKU_PROMPT, &Ask { question: "2".into() }, &spend).await.unwrap().answer.word,
        "or-haiku"
    );
    assert_eq!(
        ai.json(&MERCURY_PROMPT, &Ask { question: "3".into() }, &spend).await.unwrap().answer.word,
        "or-mercury"
    );
    assert_eq!(openai.requests().len(), 1);
    assert_eq!(openrouter.requests().len(), 2);
}

#[tokio::test]
async fn direct_only_client_without_openrouter_key_serves_direct_and_refuses_other_free() {
    let openrouter = MockServer::start([]).await;
    let openai = MockServer::start([
        MockStep::ok(openai_chat_ok("gpt-6-luna", "direct-only", 50, 0, 10)),
    ])
    .await;

    let ai = test_client(
        (&openrouter.base_url, None),
        Some((&openai.base_url, "sk-openai-key")),
        None,
    );
    let ledger = FakeLedger::open();
    let spend = ledger.paying();

    let ok = ai.json(&LUNA_PROMPT, &Ask { question: "1".into() }, &spend).await.expect("direct works");
    assert_eq!(ok.answer.word, "direct-only");

    let refused = ai
        .json(&MERCURY_PROMPT, &Ask { question: "2".into() }, &spend)
        .await
        .expect_err("non-direct model refuses without OpenRouter key");
    assert!(matches!(refused.reason, Reason::OnOurSide(OurSide::NO_WRITER_KEY)));
    assert!(refused.receipts.is_empty(), "free refusal books no row");
    assert_eq!(ledger.reservations().len(), 1);
}

// ------------------------------------------------------------------------------------------------
// 4. Error classification (429 / 5xx / 529 / 401 / 413 / timeout), window isolation, key redaction
// ------------------------------------------------------------------------------------------------

#[tokio::test]
async fn openai_and_anthropic_error_classification_and_cross_provider_fallback() {
    let openrouter = MockServer::start([]).await;
    let openai = MockServer::start([
        // 1. 429 rate_limit_exceeded -> Ending::World -> falls through to Haiku!
        MockStep::status(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": { "type": "requests", "code": "rate_limit_exceeded", "message": "secret-openai-msg" } }),
        ),
        // 2. 503 server error -> Ending::World -> RetryAfter
        MockStep::status(
            StatusCode::SERVICE_UNAVAILABLE,
            json!({ "error": { "type": "server_error", "message": "overloaded" } }),
        ),
        // 3. 400 context_length_exceeded -> Ending::TooBig -> InputTooBig
        MockStep::status(
            StatusCode::BAD_REQUEST,
            json!({ "error": { "type": "invalid_request_error", "code": "context_length_exceeded", "message": "too long" } }),
        ),
        // 4. 429 insufficient_quota -> Ending::Ours(ACCOUNT_OUT, shut=true)
        MockStep::status(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "error": { "type": "insufficient_quota", "code": "insufficient_quota", "message": "no balance" } }),
        ),
    ])
    .await;
    let anthropic = MockServer::start([
        // 1. Answers fallback from OpenAI 429
        MockStep::ok(anthropic_msg_ok("claude-haiku-5-5", "rescued", 80, 0, 0, 10)),
        // 2. 429 rate_limit_error -> Ending::World -> RetryAfter
        MockStep::status(
            StatusCode::TOO_MANY_REQUESTS,
            json!({ "type": "error", "error": { "type": "rate_limit_error", "message": "secret-ant-msg" } }),
        ),
        // 3. 529 overloaded_error -> Ending::World -> RetryAfter
        MockStep::status(
            StatusCode::from_u16(529).unwrap(),
            json!({ "type": "error", "error": { "type": "overloaded_error", "message": "busy" } }),
        ),
        // 4. 413 request_too_large -> Ending::TooBig -> InputTooBig
        MockStep::status(
            StatusCode::PAYLOAD_TOO_LARGE,
            json!({ "type": "error", "error": { "type": "request_too_large", "message": "too big" } }),
        ),
        // 5. Still succeeds AFTER OpenAI's window was shut by insufficient_quota!
        MockStep::ok(anthropic_msg_ok("claude-haiku-5-5", "isolated", 80, 0, 0, 10)),
    ])
    .await;

    let ai = test_client(
        (&openrouter.base_url, Some("sk-or")),
        Some((&openai.base_url, "sk-openai-do-not-leak")),
        Some((&anthropic.base_url, "sk-ant-do-not-leak")),
    );
    let ledger = FakeLedger::open();
    let spend = ledger.paying();

    // OpenAI 429 rate limit falls through cleanly to direct Anthropic!
    let rescued = ai
        .json(&LUNA_THEN_HAIKU, &Ask { question: "q".into() }, &spend)
        .await
        .expect("fallback to anthropic");
    assert_eq!(rescued.answer.word, "rescued");
    assert_eq!(rescued.answered_by, HAIKU_5_5);
    assert_eq!(rescued.receipts.len(), 2, "failed OpenAI attempt + Anthropic success");
    // Failed 429 settled Unknown (never $0)
    let first_charge = ledger.cost_of(&[rescued.receipts[0].id()]).await.unwrap()[0];
    assert!(matches!(first_charge, Some(Charge::Unknown { .. })));

    // OpenAI 503 -> RetryAfter
    let oai_503 = ai.json(&LUNA_PROMPT, &Ask { question: "q".into() }, &spend).await.expect_err("503");
    assert!(matches!(oai_503.reason, Reason::RetryAfter));

    // OpenAI 400 context_length_exceeded -> InputTooBig
    let oai_big = ai.json(&LUNA_PROMPT, &Ask { question: "q".into() }, &spend).await.expect_err("too big");
    assert!(matches!(oai_big.reason, Reason::InputTooBig));

    // Anthropic 429 -> RetryAfter (and never leaks key or vendor message)
    let ant_429 = ai.json(&HAIKU_PROMPT, &Ask { question: "q".into() }, &spend).await.expect_err("429");
    assert!(matches!(ant_429.reason, Reason::RetryAfter));
    assert!(!ant_429.to_string().contains("sk-ant-do-not-leak"));
    assert!(!ant_429.to_string().contains("secret-ant-msg"));

    // Anthropic 529 overloaded -> RetryAfter
    let ant_529 = ai.json(&HAIKU_PROMPT, &Ask { question: "q".into() }, &spend).await.expect_err("529");
    assert!(matches!(ant_529.reason, Reason::RetryAfter));

    // Anthropic 413 -> InputTooBig
    let ant_413 = ai.json(&HAIKU_PROMPT, &Ask { question: "q".into() }, &spend).await.expect_err("413");
    assert!(matches!(ant_413.reason, Reason::InputTooBig));

    // OpenAI 429 insufficient_quota -> OnOurSide(ACCOUNT_OUT) and shuts ONLY OpenAI window
    let oai_quota = ai.json(&LUNA_PROMPT, &Ask { question: "q".into() }, &spend).await.expect_err("quota");
    assert!(matches!(oai_quota.reason, Reason::OnOurSide(OurSide::ACCOUNT_OUT)));

    // Subsequent OpenAI json + embed fail free with WINDOW_SHUT (0 new receipts)
    let shut_json = ai.json(&LUNA_PROMPT, &Ask { question: "q".into() }, &spend).await.expect_err("shut");
    assert!(matches!(shut_json.reason, Reason::OnOurSide(OurSide::WINDOW_SHUT)));
    assert!(shut_json.receipts.is_empty());

    let shut_embed = ai.embed(&TEXT_EMBEDDING_3_SMALL, &["hi"], &spend).await.expect_err("embed shut");
    assert!(matches!(shut_embed.reason, EmbedReason::OnOurSide(OurSide::WINDOW_SHUT)));
    assert!(shut_embed.receipts.is_empty());

    // Direct Anthropic is completely unaffected by OpenAI's shut window!
    let still_open = ai.json(&HAIKU_PROMPT, &Ask { question: "q".into() }, &spend).await.expect("anthropic open");
    assert_eq!(still_open.answer.word, "isolated");
}

#[tokio::test]
async fn direct_provider_timeouts_settle_unknown_and_classify_as_retry_after() {
    let openrouter = MockServer::start([]).await;
    let openai = MockServer::start([
        MockStep::slow(Duration::from_secs(3), openai_chat_ok("gpt-6-luna", "late", 10, 0, 10)),
    ])
    .await;
    let anthropic = MockServer::start([
        MockStep::slow(Duration::from_secs(3), anthropic_msg_ok("claude-haiku-5-5", "late", 10, 0, 0, 10)),
    ])
    .await;

    let ai = test_client(
        (&openrouter.base_url, Some("sk-or")),
        Some((&openai.base_url, "sk-openai")),
        Some((&anthropic.base_url, "sk-ant")),
    );
    let ledger = FakeLedger::open();
    let spend = ledger.paying();

    let slow_ask = Ask { question: "slow".into() };
    let (oai_res, ant_res) = tokio::join!(
        ai.json(&FAST_LUNA, &slow_ask, &spend),
        ai.json(&FAST_HAIKU, &slow_ask, &spend),
    );
    let oai_err = oai_res.expect_err("openai times out at 1s");
    let ant_err = ant_res.expect_err("anthropic times out at 1s");
    assert!(matches!(oai_err.reason, Reason::RetryAfter));
    assert!(matches!(ant_err.reason, Reason::RetryAfter));
    assert_eq!(oai_err.receipts.len(), 1);
    assert_eq!(ant_err.receipts.len(), 1);

    let charges = ledger
        .cost_of(&[oai_err.receipts[0].id(), ant_err.receipts[0].id()])
        .await
        .unwrap();
    assert!(matches!(charges[0], Some(Charge::Unknown { .. })));
    assert!(matches!(charges[1], Some(Charge::Unknown { .. })));
}

#[tokio::test]
async fn wrong_model_and_invalid_keys_fail_closed_without_leaking_secrets() {
    let openrouter = MockServer::start([]).await;
    let openai = MockServer::start([
        // Sibling variant `gpt-6-luna-mini` must NOT pass as `gpt-6-luna`!
        MockStep::ok(openai_chat_ok("gpt-6-luna-mini", "wrong", 10, 0, 10)),
    ])
    .await;
    let ai = test_client(
        (&openrouter.base_url, Some("sk-or")),
        Some((&openai.base_url, "sk-openai")),
        None,
    );
    let spend = FakeLedger::open().paying();
    let wrong = ai.json(&LUNA_PROMPT, &Ask { question: "q".into() }, &spend).await.expect_err("wrong model");
    assert!(matches!(wrong.reason, Reason::OnOurSide(OurSide::SERVED_ANOTHER_MODEL)));

    // Public API backwards-compatibility & invalid header key check (no hold booked, no key leaked)
    let bad_secret = "sk-bad\nnewline";
    let public_ai = AiClient::new(
        Keys { openrouter: "sk-or", typesafe: None, assemblyai: None },
        Clock::manual(Time::UNIX_EPOCH).0,
    )
    .with_direct_openai(bad_secret)
    .with_direct_anthropic("");

    let ledger = FakeLedger::open();
    let spend = ledger.paying();

    let oai_bad = public_ai.json(&LUNA_PROMPT, &Ask { question: "q".into() }, &spend).await.expect_err("bad openai key");
    assert!(matches!(oai_bad.reason, Reason::OnOurSide(OurSide::KEY_REFUSED)));
    assert!(oai_bad.receipts.is_empty());
    assert!(!oai_bad.to_string().contains("sk-bad"));

    let ant_bad = public_ai.json(&HAIKU_PROMPT, &Ask { question: "q".into() }, &spend).await.expect_err("empty anthropic key");
    assert!(matches!(ant_bad.reason, Reason::OnOurSide(OurSide::KEY_REFUSED)));
    assert!(ant_bad.receipts.is_empty());
    assert!(ledger.reservations().is_empty(), "invalid keys book zero holds");

    // Verify model name matching rules directly
    assert!(LUNA.reported_as("openai/gpt-6-luna"));
    assert!(LUNA.reported_as("gpt-6-luna"));
    assert!(LUNA.reported_as("gpt-6-luna-2026-09-01"));
    assert!(!LUNA.reported_as("gpt-6-luna-mini"));
    assert!(HAIKU_5_5.reported_as("anthropic/claude-haiku-5.5"));
    assert!(HAIKU_5_5.reported_as("claude-haiku-5-5"));
    assert!(HAIKU_5_5.reported_as("claude-haiku-5-5-20260901"));
    assert!(!HAIKU_5_5.reported_as("claude-sonnet-5-5"));
    assert!(SONNET_5_5.reported_as("claude-sonnet-5-5-20261001"));
}

#[derive(Debug, Deserialize, JsonSchema, PartialEq, Eq)]
#[serde(tag = "decision", rename_all = "snake_case")]
enum IndexedDecision {
    Unresolved,
    Resolved {
        candidate_index: usize,
        quote_index: Option<u32>,
        /// Field names matching JSON Schema constraint keywords must never be stripped.
        minimum: u32,
        maximum: u32,
    },
}

static INDEXED_HAIKU: Prompt<Ask, IndexedDecision> =
    Prompt::new("direct-indexed-haiku", "Pick a candidate.", &[HAIKU_5_5], 256);

fn contains_key_outside_properties(node: &Value, forbidden: &[&str]) -> Option<String> {
    let Value::Object(map) = node else { return None };
    for &key in forbidden {
        if map.contains_key(key) {
            return Some(key.to_owned());
        }
    }
    for map_key in ["properties", "$defs", "definitions"] {
        if let Some(Value::Object(entries)) = map.get(map_key) {
            for sub in entries.values() {
                if let Some(found) = contains_key_outside_properties(sub, forbidden) {
                    return Some(found);
                }
            }
        }
    }
    for single in ["items", "additionalProperties", "not", "if", "then", "else"] {
        if let Some(sub) = map.get(single) {
            if let Some(found) = contains_key_outside_properties(sub, forbidden) {
                return Some(found);
            }
        }
    }
    for list in ["anyOf", "oneOf", "allOf", "prefixItems"] {
        if let Some(Value::Array(subs)) = map.get(list) {
            for sub in subs {
                if let Some(found) = contains_key_outside_properties(sub, forbidden) {
                    return Some(found);
                }
            }
        }
    }
    None
}

#[tokio::test]
async fn anthropic_sanitizes_output_and_tool_schemas_without_dropping_property_names() {
    let raw_schema = crate::schema::sent::<IndexedDecision>();
    assert_eq!(
        contains_key_outside_properties(&raw_schema, &["minimum"]),
        Some("minimum".to_owned()),
        "schemars emits minimum: 0 for usize/u32 before Anthropic wire sanitization"
    );

    let openrouter = MockServer::start([]).await;
    let anthropic = MockServer::start([
        MockStep::ok(json!({
            "id": "msg_indexed",
            "type": "message",
            "role": "assistant",
            "model": "claude-haiku-5-5",
            "content": [{
                "type": "text",
                "text": r#"{"answer":{"decision":"resolved","candidate_index":0,"quote_index":2,"minimum":1,"maximum":5},"declined":null}"#
            }],
            "stop_reason": "end_turn",
            "usage": { "input_tokens": 50, "output_tokens": 20 }
        })),
    ])
    .await;

    let ai = test_client(
        (&openrouter.base_url, Some("sk-or")),
        None,
        Some((&anthropic.base_url, "sk-ant")),
    );
    let spend = FakeLedger::open().paying();

    let answered = ai
        .json(&INDEXED_HAIKU, &Ask { question: "which?".into() }, &spend)
        .await
        .expect("sanitized schema succeeds");
    assert_eq!(
        answered.answer,
        IndexedDecision::Resolved {
            candidate_index: 0,
            quote_index: Some(2),
            minimum: 1,
            maximum: 5,
        }
    );

    let reqs = anthropic.requests();
    assert_eq!(reqs.len(), 1);
    let sent_schema = &reqs[0].body["output_config"]["format"]["schema"];
    assert_eq!(
        contains_key_outside_properties(
            sent_schema,
            &["minimum", "maximum", "exclusiveMinimum", "exclusiveMaximum", "multipleOf", "format"],
        ),
        None,
        "Anthropic wire schema must not carry unsupported integer constraints: {sent_schema}"
    );
    // Struct fields literally named `minimum` and `maximum` must survive intact.
    let resolved_props = sent_schema["$defs"]["IndexedDecision"]["anyOf"][1]["properties"]
        .as_object()
        .expect("resolved properties object");
    assert_eq!(resolved_props["candidate_index"], json!({ "type": "integer" }));
    assert_eq!(resolved_props["quote_index"], json!({ "type": ["integer", "null"] }));
    assert_eq!(resolved_props["minimum"]["type"], json!("integer"));
    assert_eq!(resolved_props["maximum"], json!({ "type": "integer" }));
}

#[test]
fn anthropic_sanitize_schema_handles_min_items_formats_and_empty_cached_prefix() {
    let raw = json!({
        "type": "object",
        "properties": {
            "minimum": { "type": "integer", "format": "uint32", "minimum": 0, "maximum": 100 },
            "ratio": { "type": "number", "format": "double", "exclusiveMinimum": 0.0, "exclusiveMaximum": 1.0, "multipleOf": 0.1 },
            "one_item": { "type": "array", "items": { "type": "string" }, "minItems": 1, "maxItems": 10, "uniqueItems": true },
            "two_items": { "type": "array", "items": { "type": "string" }, "minItems": 2 },
            "created_at": { "type": "string", "format": "date-time" },
            "custom_fmt": { "type": "string", "format": "custom-bogus" },
            "nullable_uuid": { "type": ["string", "null"], "format": "uuid" },
            "bag": { "type": "object", "properties": {}, "required": [], "additionalProperties": false, "minProperties": 1, "maxProperties": 4 }
        },
        "required": ["minimum", "ratio", "one_item", "two_items", "created_at", "custom_fmt", "nullable_uuid", "bag"],
        "additionalProperties": false
    });

    let clean = crate::anthropic::sanitize_schema(&raw);
    let props = clean["properties"].as_object().unwrap();

    assert_eq!(props["minimum"], json!({ "type": "integer" }));
    assert_eq!(props["ratio"], json!({ "type": "number" }));
    assert_eq!(props["one_item"], json!({ "type": "array", "items": { "type": "string" }, "minItems": 1 }));
    assert_eq!(props["two_items"], json!({ "type": "array", "items": { "type": "string" } }));
    assert_eq!(props["created_at"], json!({ "type": "string", "format": "date-time" }));
    assert_eq!(props["custom_fmt"], json!({ "type": "string" }));
    assert_eq!(props["nullable_uuid"], json!({ "type": ["string", "null"], "format": "uuid" }));
    assert_eq!(props["bag"], json!({ "type": "object", "properties": {}, "required": [], "additionalProperties": false }));

    // Empty cached_prefix must not emit an empty text block with cache_control (Anthropic 400).
    let call = crate::vendor::WriteCall {
        model: HAIKU_5_5,
        system: "sys".into(),
        turns: Arc::from([crate::chat::Turn::User { text: "hello".into() }]),
        max_tokens: 64,
        schema_name: "empty-prefix",
        schema: Arc::new(raw),
        picture: None,
        cached_prefix: Some(String::new()),
        repair: None,
        tools: Some(Arc::new(crate::vendor::Tools {
            offered: vec![crate::vendor::WireTool {
                name: "pick".into(),
                description: "pick index".into(),
                parameters: json!({
                    "type": "object",
                    "properties": { "idx": { "type": "integer", "format": "uint", "minimum": 0 } },
                    "required": ["idx"],
                    "additionalProperties": false
                }),
            }],
            callable: true,
        })),
        input: None,
    };
    let encoded: Value = serde_json::from_slice(&crate::anthropic::encode(&call).unwrap()).unwrap();
    assert_eq!(encoded["messages"][0]["content"], json!("hello"));
    assert_eq!(encoded["tools"][0]["input_schema"]["properties"]["idx"], json!({ "type": "integer" }));
}

#[test]
fn openai_and_anthropic_sanitize_ref_siblings_const_and_integer_formats() {
    #[derive(serde::Serialize, serde::Deserialize, JsonSchema)]
    #[serde(rename_all = "snake_case")]
    enum CalcOp { Add, Sub, Mul, Div, PercentOf, RatioPercent }

    #[derive(serde::Serialize, serde::Deserialize, JsonSchema)]
    #[serde(tag = "kind", rename_all = "snake_case")]
    enum Stage2Part {
        Text { text: String },
        Figure {
            /// display
            display: String,
            /// quote
            source_quote: String,
            /// passage
            #[serde(default)]
            passage: Option<String>,
        },
        Calculated {
            /// display
            display: String,
            /// Arithmetic operation combining `left_quote` and `right_quote`.
            op: CalcOp,
            left_quote: String,
            #[serde(default)]
            left_passage: Option<String>,
            right_quote: String,
            #[serde(default)]
            right_passage: Option<String>,
        },
    }

    #[derive(serde::Serialize, serde::Deserialize, JsonSchema)]
    struct Stage2Sentence {
        /// paragraph
        #[serde(default)]
        paragraph: u8,
        #[serde(default)]
        parts: Vec<Stage2Part>,
        #[serde(default)]
        passages: Vec<String>,
        #[serde(default)]
        thin: bool,
    }

    #[derive(serde::Serialize, serde::Deserialize, JsonSchema)]
    struct Stage2ProcedureStepDraft {
        order: i32,
        text: String,
        #[serde(default)]
        default: String,
        #[serde(default)]
        format: String,
    }

    #[derive(serde::Serialize, serde::Deserialize, JsonSchema)]
    struct RawEditorialDraft {
        headline: String,
        #[serde(default)]
        sentences: Vec<Stage2Sentence>,
        #[serde(default)]
        steps: Vec<Stage2ProcedureStepDraft>,
    }

    fn assert_no_ref_siblings_or_const(node: &Value) {
        if let Value::Object(map) = node {
            if map.contains_key("$ref") {
                assert_eq!(map.len(), 1, "$ref must not have sibling keys: {node}");
            }
            assert!(!map.contains_key("const"), "const must be rewritten to single-element enum: {node}");
            for (k, v) in map {
                if k == "properties" || k == "$defs" || k == "definitions" {
                    if let Value::Object(entries) = v {
                        for sub in entries.values() {
                            assert_no_ref_siblings_or_const(sub);
                        }
                    }
                } else if matches!(k.as_str(), "items" | "additionalProperties" | "not" | "if" | "then" | "else") {
                    assert_no_ref_siblings_or_const(v);
                } else if matches!(k.as_str(), "anyOf" | "oneOf" | "allOf" | "prefixItems") {
                    if let Value::Array(subs) = v {
                        for sub in subs {
                            assert_no_ref_siblings_or_const(sub);
                        }
                    }
                }
            }
        }
    }

    let raw = crate::schema::sent::<RawEditorialDraft>();
    // Confirm the raw schema actually triggers the schemars patterns we guard against.
    let raw_op = &raw["$defs"]["Stage2Part"]["anyOf"][2]["properties"]["op"];
    assert!(raw_op.get("$ref").is_some() && raw_op.get("description").is_some());
    assert!(contains_key_outside_properties(&raw, &["format", "minimum", "maximum", "default", "const"]).is_some());

    let openai = crate::openai::sanitize_schema(&raw);
    assert_no_ref_siblings_or_const(&openai);
    assert_eq!(
        contains_key_outside_properties(
            &openai,
            &["format", "minimum", "maximum", "default", "const", "minItems", "maxItems"]
        ),
        None
    );
    assert_eq!(
        openai["$defs"]["Stage2Part"]["anyOf"][2]["properties"]["op"],
        json!({ "$ref": "#/$defs/CalcOp" })
    );
    assert_eq!(
        openai["$defs"]["Stage2Part"]["anyOf"][0]["properties"]["kind"],
        json!({ "type": "string", "enum": ["text"] })
    );
    // Literal property names `default` and `format` inside `properties` must be preserved.
    let step_props = openai["$defs"]["Stage2ProcedureStepDraft"]["properties"].as_object().unwrap();
    assert!(step_props.contains_key("default"));
    assert!(step_props.contains_key("format"));
    assert_eq!(step_props["order"], json!({ "type": "integer" }));

    let anthropic = crate::anthropic::sanitize_schema(&raw);
    assert_no_ref_siblings_or_const(&anthropic);
    assert_eq!(
        contains_key_outside_properties(
            &anthropic,
            &["format", "minimum", "maximum", "default", "const"]
        ),
        None
    );
    // Literal property names `default` and `format` inside `properties` must be preserved on Anthropic too.
    let anth_step_props = anthropic["$defs"]["Stage2ProcedureStepDraft"]["properties"].as_object().unwrap();
    assert!(anth_step_props.contains_key("default"));
    assert!(anth_step_props.contains_key("format"));
    assert_eq!(
        anthropic["$defs"]["Stage2Part"]["anyOf"][2]["properties"]["op"],
        json!({ "$ref": "#/$defs/CalcOp" })
    );
    assert_eq!(
        anthropic["$defs"]["Stage2Part"]["anyOf"][0]["properties"]["kind"],
        json!({ "type": "string", "enum": ["text"] })
    );
}

#[tokio::test]
async fn direct_anthropic_grammar_too_large_falls_back_to_output_tool_and_caches() {
    let openrouter = MockServer::start([]).await;
    let grammar_400 = json!({
        "type": "error",
        "error": {
            "type": "invalid_request_error",
            "message": "The compiled grammar is too large, which would cause performance issues. Simplify your tool schemas or reduce the number of strict tools."
        }
    });
    let tool_ok_1 = json!({
        "id": "msg_fb1",
        "type": "message",
        "role": "assistant",
        "model": "claude-haiku-5-5",
        "content": [
            { "type": "text", "text": "Returning structured answer." },
            {
                "type": "tool_use",
                "id": "toolu_out_1",
                "name": "__ai_client_output",
                "input": { "answer": { "word": "first" }, "declined": null }
            }
        ],
        "stop_reason": "tool_use",
        "usage": { "input_tokens": 100, "output_tokens": 50 }
    });
    let tool_ok_2 = json!({
        "id": "msg_fb2",
        "type": "message",
        "role": "assistant",
        "model": "claude-haiku-5-5",
        "content": [
            {
                "type": "tool_use",
                "id": "toolu_out_2",
                "name": "__ai_client_output",
                "input": { "answer": { "word": "second" }, "declined": null }
            }
        ],
        "stop_reason": "tool_use",
        "usage": { "input_tokens": 100, "output_tokens": 50 }
    });

    let anthropic = MockServer::start([
        // Call 1 attempt 1: strict output_config hits grammar-too-large 400
        MockStep::status(StatusCode::BAD_REQUEST, grammar_400),
        // Call 1 retry: automatic non-strict __ai_client_output forced tool succeeds
        MockStep::ok(tool_ok_1),
        // Call 2: cached schema hash skips straight to __ai_client_output with zero extra 400
        MockStep::ok(tool_ok_2),
    ])
    .await;

    let ai = test_client(
        (&openrouter.base_url, Some("sk-or-unused")),
        None,
        Some((&anthropic.base_url, "sk-ant-secret")),
    );
    let ledger = FakeLedger::open();
    let spend = ledger.paying();

    let first = ai
        .json(&HAIKU_PROMPT, &Ask { question: "One?".into() }, &spend)
        .await
        .expect("grammar-too-large must succeed via non-strict output tool");
    assert_eq!(first.answer, Answer { word: "first".into() });
    assert_eq!(first.answered_by, HAIKU_5_5);

    let second = ai
        .json(&HAIKU_PROMPT, &Ask { question: "Two?".into() }, &spend)
        .await
        .expect("cached schema must skip straight to non-strict output tool");
    assert_eq!(second.answer, Answer { word: "second".into() });

    let reqs = anthropic.requests();
    assert_eq!(reqs.len(), 3, "call 1 = 400 + fallback; call 2 = direct cached fallback");
    assert!(reqs[0].body.get("output_config").is_some());
    assert!(reqs[0].body.get("tools").is_none());

    for req in [&reqs[1], &reqs[2]] {
        assert!(req.body.get("output_config").is_none());
        assert_eq!(req.body["tool_choice"], json!({ "type": "tool", "name": "__ai_client_output" }));
        assert_eq!(req.body["tools"][0]["name"], json!("__ai_client_output"));
        assert!(req.body["tools"][0].get("strict").is_none(), "fallback tool must NOT set strict: true");
        assert!(req.body["tools"][0]["input_schema"].is_object());
    }
}

#[tokio::test]
async fn direct_anthropic_non_grammar_400_does_not_retry_fallback() {
    let openrouter = MockServer::start([]).await;
    let billing_400 = json!({
        "type": "error",
        "error": {
            "type": "invalid_request_error",
            "message": "Your credit balance is too low to access the Anthropic API."
        }
    });
    let anthropic = MockServer::start([MockStep::status(StatusCode::BAD_REQUEST, billing_400)]).await;
    let ai = test_client(
        (&openrouter.base_url, Some("sk-or-unused")),
        None,
        Some((&anthropic.base_url, "sk-ant-secret")),
    );
    let ledger = FakeLedger::open();
    let spend = ledger.paying();

    let err = ai
        .json(&HAIKU_PROMPT, &Ask { question: "Fail?".into() }, &spend)
        .await
        .expect_err("credit balance 400 must fail immediately without fallback retry");
    assert_eq!(err.trouble(), crate::Trouble::OurSetup);
    assert_eq!(anthropic.requests().len(), 1);
}

#[tokio::test]
async fn direct_anthropic_tool_choice_unsupported_falls_back_to_prompt_only_and_caches() {
    const SONNET_PROMPT: Prompt<Ask, Answer> =
        Prompt::new("direct-sonnet-prompt-only", "Answer with one word.", &[SONNET_5_5], 64);

    let openrouter = MockServer::start([]).await;
    let grammar_400 = json!({
        "type": "error",
        "error": {
            "type": "invalid_request_error",
            "message": "The compiled grammar is too large, which would cause performance issues. Simplify your tool schemas or reduce the number of strict tools."
        }
    });
    let tool_choice_400 = json!({
        "type": "error",
        "error": {
            "type": "invalid_request_error",
            "message": "tool_choice: type \"tool\" and \"any\" are not supported for this model."
        }
    });
    let prompt_ok_1 = json!({
        "id": "msg_po1",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-5-5",
        "content": [
            { "type": "text", "text": "```json\n{\"answer\":{\"word\":\"first\"},\"declined\":null}\n```" }
        ],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 120, "output_tokens": 40 }
    });
    let prompt_ok_2 = json!({
        "id": "msg_po2",
        "type": "message",
        "role": "assistant",
        "model": "claude-sonnet-5-5",
        "content": [
            { "type": "text", "text": "{\"answer\":{\"word\":\"second\"},\"declined\":null}" }
        ],
        "stop_reason": "end_turn",
        "usage": { "input_tokens": 120, "output_tokens": 40 }
    });

    let anthropic = MockServer::start([
        // Call 1 attempt 1: strict output_config hits grammar-too-large 400
        MockStep::status(StatusCode::BAD_REQUEST, grammar_400),
        // Call 1 attempt 2: OutputTool hits tool_choice unsupported 400 (as on claude-sonnet-5-5)
        MockStep::status(StatusCode::BAD_REQUEST, tool_choice_400),
        // Call 1 attempt 3: PromptOnly succeeds (fenced JSON stripped cleanly)
        MockStep::ok(prompt_ok_1),
        // Call 2: cached PromptOnly skips BOTH 400s and succeeds in 1 request
        MockStep::ok(prompt_ok_2),
    ])
    .await;

    let ai = test_client(
        (&openrouter.base_url, Some("sk-or-unused")),
        None,
        Some((&anthropic.base_url, "sk-ant-secret")),
    );
    let ledger = FakeLedger::open();
    let spend = ledger.paying();

    let first = ai
        .json(&SONNET_PROMPT, &Ask { question: "One?".into() }, &spend)
        .await
        .expect("tool_choice unsupported must fall back to PromptOnly");
    assert_eq!(first.answer, Answer { word: "first".into() });
    assert_eq!(first.answered_by, SONNET_5_5);

    let second = ai
        .json(&SONNET_PROMPT, &Ask { question: "Two?".into() }, &spend)
        .await
        .expect("cached PromptOnly must skip straight to prompt-schema mode");
    assert_eq!(second.answer, Answer { word: "second".into() });

    let reqs = anthropic.requests();
    assert_eq!(reqs.len(), 4, "call 1 = strict 400 + output_tool 400 + prompt_only 200; call 2 = direct prompt_only 200");
    assert!(reqs[0].body.get("output_config").is_some());
    assert_eq!(reqs[1].body["tool_choice"], json!({ "type": "tool", "name": "__ai_client_output" }));

    for req in [&reqs[2], &reqs[3]] {
        assert!(req.body.get("output_config").is_none());
        assert!(req.body.get("tools").is_none());
        assert!(req.body.get("tool_choice").is_none());
        let sys = req.body["system"].as_str().expect("system prompt string");
        assert!(sys.contains("Reply with ONLY a single raw JSON object"), "PromptOnly must embed schema instruction in system");
    }
}
