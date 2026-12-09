# ai-client

Budget-enforced, typed, multi-vendor AI model calls for Rust across five verbs: `json`, `decide`, `embed`, `transcribe`, and `chat`.

Every verb follows one uniform call shape:

```rust,ignore
ai.<verb>(&JOB, input, .., &spend) // returns an inert #[must_use] Call<'a, K>
    .validate(|ans| ...)           // optional (json / chat)
    .tool(my_tool)                 // optional (chat)
    .observer(my_observer)         // optional (all verbs)
    .await
```

## The problem

Calling AI providers directly from product code tends to accumulate silent hazards:

- **Unbounded spend:** An uncapped retry loop, a huge prompt, or a reasoning model burning hidden tokens runs up a bill nobody authorized.
- **Swallowed money stops:** Turning "out of money" into `anyhow::Error` makes callers retry or report a generic failure instead of stopping cleanly.
- **Abandoned receipts:** Wrapping a model call in `tokio::time::timeout` or dropping a future mid-flight loses the receipt while the vendor still bills the request.
- **Prompt/schema drift & privacy leaks:** Reordering struct fields, forgetting `data_collection: "deny"`, triggering surprise PDF OCR charges, or echoing vendor error bodies/user text into logs and errors.
- **Unguarded classifier rollouts & fragile tool loops:** Shipping fast classifiers without calibration evidence, or crashing mid-tool-call and double-executing side effects on restart.

`ai-client` solves these at the type and runtime boundary:

- **No `Spend`, no paid call:** Every verb takes `&budget::Spend` per call (never boot-time). Reservations hold conservative upper bounds (1 token/byte + vendor envelope + full `max_tokens`, or a fixed `4,800`-token visual hold for `Picture`), then settle to the vendor's stated bill—or stay counted at the hold if the bill is missing.
- **Money stops are typed endings, never `Error`:** Every call returns `Result<Answered<T>, Unanswered<R>>`, both carrying `receipts: Vec<PaidRef>`. `Unanswered<R>` deliberately does **not** implement `std::error::Error`; inspect `unanswered.money_stopped()`, `unanswered.trouble()`, or match the exhaustive reason enum.
- **In-flight settlement safety:** Each paid attempt runs in a spawned task under an `ai_client.call` tracing span. Dropping the caller's future cancels subsequent fallback attempts while letting the in-flight `budget::Spend::pay` settle and notify any `Observer`. Timeouts (`GiveUp`) always live *inside* `pay`.
- **Compile-time job guarantees:** `Prompt::new` is `const fn`: it rejects empty model lists, keeps audio models out of prompts, and rejects blind models (`MERCURY_2_5`) in `Prompt<Picture, O>` at compile time. `Embedding` cannot enter a `Prompt`, and writing models cannot enter `embed`.
- **Zero-leak diagnostics & privacy pins:** OpenRouter calls always set `data_collection: "deny"`, `stream: false`, `Policy::none()` redirects, and native PDF parsing (`pdf: { engine: "native" }`). User input and raw vendor error bodies never appear in errors, `Debug` output, or spans.
- **Per-vendor 300s circuit breakers:** Account-wide failures (401/402/auth) shut only that vendor's window for 300s using `clock::Stopwatch`; model-specific 404s do not shut the vendor.

## How to use it

### Installation & features

Add `ai-client` alongside `budget` and `clock` in `Cargo.toml`:

```toml
[dependencies]
ai-client = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>" }
budget = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>", default-features = false }
clock = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>" }

[dev-dependencies]
ai-client = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>", features = ["fakes"] }
budget = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>", default-features = false, features = ["fakes"] }
clock = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>", features = ["testkit"] }
```

- Default build: organ-safe (`budget` with `default-features = false`, no `sqlx`).
- Feature `fakes`: exposes `ai_client::fakes` (`Script`, `Reply`, `Recorded`, `InMemoryHistory`, `answered`, `ended`) and `AiClient::scripted` for dev/test builds only.

### Supported models & vendors

Models are closed constants (never constructed from arbitrary strings):

| Constant | Type | Vendor | Maker | Sight | Default `GiveUp` |
|---|---|---|---|---|---|
| `MERCURY_2_5` | `Model` | OpenRouter | `Inception` | Text only | 10s (measured) |
| `LUNA` | `Model` | OpenRouter | `OpenAi` | Pictures | 14s (measured) |
| `HAIKU_5_5` | `Model` | OpenRouter | `Anthropic` | Pictures | 10s (measured) |
| `SONNET_5_5` | `Model` | OpenRouter | `Anthropic` | Pictures | 120s (gateway) |
| `TEXT_EMBEDDING_3_SMALL` | `Embedding` | OpenRouter | `OpenAi` | — | 120s (gateway) |
| `UNIVERSAL_3_5_PRO` | `Model` | AssemblyAI | `AssemblyAi` | Audio | 6,160s |
| `UNIVERSAL_2` | `Model` | AssemblyAI | `AssemblyAi` | Audio | 6,160s |

`Check` (`decide`) routes through TypeSafe's pinned Jev model (`jev-1.13.0`, 3s `GiveUp`) with a typed fallback `Prompt` or fixed answer.

### Constructing a client & gating starts

```rust,no_run
use ai_client::{AiClient, CallStarts, Keys};
use clock::Clock;

let ai = AiClient::new(
    Keys {
        openrouter: &openrouter_key,
        typesafe: typesafe_key.as_deref(),
        assemblyai: assemblyai_key.as_deref(),
    },
    Clock::real(),
);

// Optional synchronous start gate for graceful drain / pause:
let starts = CallStarts::default();
let gated_ai = ai.with_call_starts(starts.clone());
// Later: starts.pause(); starts.resume(); starts.close();
```

### Handling outcomes

- `Ok(Answered { answer, answered_by, receipts, .. })` — typed answer, which `Model` produced it, and every `PaidRef` receipt in attempt order.
- `Err(Unanswered { reason, receipts, .. })`:
  - `unanswered.money_stopped()` — `true` for `OutOfMoney` or `BudgetStopped`.
  - `unanswered.trouble()` — collapses any verb's reason into `Trouble::{TheInput, OurLimit, TheModel, OurSetup, Money}`.
  - Reason enums per verb: `Reason` (`json`, `decide`), `EmbedReason` (`embed`), `TranscribeReason` (`transcribe`), `ChatReason` (`chat`).

### Prompt & check digests

`Prompt::digest()` and `Check::digest()` compute stable SHA-256 content digests over instructions and schemas while ignoring operational knobs (`models`, `max_tokens`, `give_up`, `request_byte_limit`), making them directly usable as `prompt_digest` in [`attest`](../attest/README.md).

## Examples

### 1. Structured JSON extraction with validation, byte bounds, and pre-flight checks

```rust
use std::num::NonZeroUsize;
use ai_client::{AiClient, GiveUp, Prompt, Reason, Trouble, HAIKU_5_5, LUNA, MERCURY_2_5};
use budget::Spend;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Serialize, JsonSchema)]
struct Brief {
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct Summary {
    headline: String,
}

static SUMMARIZE: Prompt<Brief, Summary> = Prompt::new(
    "summarize-brief",
    "Write a concise factual headline for the brief.",
    &[MERCURY_2_5, LUNA],
    512,
)
.give_up_after(GiveUp::measured(45, "2026-10-07 long-input eval: max 38s"))
.with_request_byte_limit(NonZeroUsize::new(32_000).unwrap());

async fn summarize(ai: &AiClient, brief: &Brief, spend: &Spend) -> Result<Summary, String> {
    // Free pre-flight helpers (no client or network needed):
    let _max_hold = SUMMARIZE.maximum_reservation();
    let _bytes_remaining = SUMMARIZE.room_left(brief);
    let _independent = SUMMARIZE.independent_of(&[HAIKU_5_5.maker()]);

    match ai
        .json(&SUMMARIZE, brief, spend)
        .validate(|s| {
            if s.headline.trim().is_empty() {
                Err("headline must not be empty".into()) // triggers 1 bounded repair ask
            } else {
                Ok(())
            }
        })
        .await
    {
        Ok(answered) => Ok(answered.answer),
        Err(unanswered) if unanswered.money_stopped() => Err("budget stopped".into()),
        Err(unanswered) => match unanswered.reason {
            Reason::Declined(declined) => {
                // Display is safe ("declined by ..."); untrusted model notes live in explanations()
                let _notes: Vec<_> = declined.explanations().collect();
                Err(declined.to_string())
            }
            _ => match unanswered.trouble() {
                Trouble::TheModel => Err("model failed or unreadable".into()),
                _ => Err(unanswered.to_string()),
            },
        },
    }
}
```

### 2. Visual document & image reading (`Prompt<Picture, O>`)

`Prompt<Picture, O>` enforces at compile time that every listed model supports vision (`LUNA`, `HAIKU_5_5`, `SONNET_5_5`). Putting `MERCURY_2_5` in the model slice is a compile error.

```rust
use ai_client::{AiClient, ImageFormat, Picture, Prompt, HAIKU_5_5, LUNA};
use budget::Spend;
use bytes::Bytes;
use schemars::JsonSchema;
use serde::Deserialize;

#[derive(Deserialize, JsonSchema)]
struct PageText {
    text: String,
}

static READ_PAGE: Prompt<Picture, PageText> = Prompt::new(
    "read-page",
    "Transcribe the printed text verbatim.",
    &[LUNA, HAIKU_5_5],
    4_000,
);

async fn read_visuals(ai: &AiClient, pdf: Bytes, png: Bytes, spend: &Spend) {
    let _pdf = ai.json(&READ_PAGE, &Picture::pdf_page(pdf), spend).await;
    let _img = ai.json(&READ_PAGE, &Picture::image(ImageFormat::Png, png), spend).await;
}
```

### 3. Closed-choice classification with `#[derive(Choices)]`, `Check`, and `Record`

`#[derive(Choices)]` (from [`ai-client-derive`](./derive/README.md)) generates one canonical list of snake_case option keys for TypeSafe's Jev, the fallback JSON schema, and deserialization.

```rust
use ai_client::{AiClient, Check, Choices, Prompt, Record, LUNA};
use budget::Spend;
use schemars::JsonSchema;
use serde::Serialize;

#[derive(Choices, Clone, Copy, Debug, PartialEq, Eq)]
enum Admission {
    #[choice("Contains a concrete civic decision or scheduled action.")]
    Keep,
    #[choice("Routine announcement or chatter with no decision.")]
    Drop,
}

#[derive(Serialize, JsonSchema)]
struct Post {
    text: String,
}

static FALLBACK: Prompt<Post, Admission> =
    Prompt::new("admit-fallback", "Decide whether to keep or drop.", &[LUNA], 100);

// Calibration record tied to ADMIT.digest():
static RECORD: Record = Record::new(
    "admit-post:<64-hex-check-digest>",
    950_000, // strictly > 0.95 confidence cut
    "evals/admit-2026-10.json",
);

// Lifecycle modes:
//   .measuring("2026-12-31", 500)  — shadow-measure Jev while serving fallback
//   .measured_in(&RECORD)          — serve Jev above cut, else fallback
//   Check::jev_first(...)          — route Jev first with fallback
static ADMIT: Check<Post, Admission> =
    Check::otherwise("admit-post", "Decide whether to keep or drop.", &FALLBACK)
        .measured_in(&RECORD);

async fn classify(ai: &AiClient, post: &Post, spend: &Spend) {
    let _cache_key = ADMIT.digest_with_fallback();
    let _res = ai.decide(&ADMIT, post, spend).await;
}
```

### 4. Crash-resumable tool-calling chat with typed + runtime tools and an `Observer`

`chat` persists every assistant reply and tool output through your `History` before acting on it, assigns deterministic `call_number`s (`0, 1, 2, ...`) for idempotent tool execution across crashes, strips strict-mode `null`s on optional tool arguments, and forces a final non-tool answer on the last allowed request (`max_requests`).

```rust
use ai_client::{
    AiClient, CallEvent, ChatOptions, ChatPrompt, ChatReason, History, HistoryFailed,
    Observer, Prompt, Tool, ToolDefinition, ToolFailed, ValidArguments, LUNA,
};
use budget::Spend;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Serialize, JsonSchema)]
struct Brief {
    question: String,
}

#[derive(Deserialize, JsonSchema)]
struct FinalAnswer {
    reply: String,
}

static AGENT: ChatPrompt<Brief, FinalAnswer> = Prompt::new(
    "research-agent",
    "Answer the question using tools when needed.",
    &[LUNA],
    1_000,
)
.with_chat(ChatOptions {
    max_requests: 4,
    largest_history: 40_000,
});

#[derive(Deserialize, JsonSchema)]
struct SearchArgs {
    query: String,
    #[serde(default)]
    limit: Option<u32>,
}

#[derive(Serialize)]
struct SearchOut {
    hits: Vec<String>,
}

struct SearchTool;
impl Tool for SearchTool {
    type Arguments = SearchArgs;
    type Output = SearchOut;

    fn definition(&self) -> ToolDefinition<SearchArgs> {
        ToolDefinition::new("search", "Search indexed documents.").with_output_limit(8_192)
    }

    async fn execute(&self, args: SearchArgs, call_number: usize) -> Result<SearchOut, ToolFailed> {
        // `call_number` is deterministic across restarts for idempotent effects.
        let _ = (args, call_number);
        Ok(SearchOut { hits: vec![] })
    }
}

struct DynamicCardTool(ToolDefinition<ValidArguments>);
impl Tool for DynamicCardTool {
    type Arguments = ValidArguments;
    type Output = serde_json::Value;

    fn definition(&self) -> ToolDefinition<ValidArguments> {
        self.0.clone()
    }

    async fn execute(&self, args: ValidArguments, _n: usize) -> Result<serde_json::Value, ToolFailed> {
        Ok(json!({ "rendered": args.as_json() }))
    }
}

struct ReceiptObserver;
impl Observer for ReceiptObserver {
    fn observe(&self, event: &CallEvent<'_>) {
        if let CallEvent::AttemptPaid { request, model, receipt } = event {
            tracing::info!(request, %model, ?receipt, "paid attempt settled");
        }
    }
}

async fn run_agent<H: History>(ai: &AiClient, history: &H, brief: &Brief, spend: &Spend) {
    // Persist the opening user message once when creating the conversation row:
    let opening = AGENT.opening(brief).expect("opening fits largest_history");
    let _ = history.append(0, &opening).await;

    let runtime_def = ToolDefinition::<ValidArguments>::from_schema(
        "render_card",
        "Render a summary card.",
        json!({
            "type": "object",
            "properties": { "title": { "type": "string" } },
            "required": ["title"]
        }),
    )
    .expect("valid JSON Schema 2020-12");

    match ai
        .chat(&AGENT, history, spend)
        .tool(SearchTool)
        .tool(DynamicCardTool(runtime_def))
        .observer(ReceiptObserver)
        .validate(|a| if a.reply.is_empty() { Err("reply cannot be empty".into()) } else { Ok(()) })
        .await
    {
        Ok(answered) => {
            let _ = (answered.answer.reply, answered.receipts);
        }
        Err(unanswered) => match unanswered.reason {
            ChatReason::HistoryFailed(HistoryFailed::RowTaken) => { /* another worker owns this turn */ }
            ChatReason::ToolFailed(err) => { let _ = err; }
            ChatReason::HistoryFailed(HistoryFailed::StoreBroke(err)) => { let _ = err; }
            ChatReason::Asking(reason) => { let _ = reason; }
        },
    }
}
```

### 5. Batch embeddings, streamed audio transcription, and `tracing` span attachment

```rust
use std::future::IntoFuture;
use std::time::Duration;
use ai_client::{AiClient, Transcriber, TEXT_EMBEDDING_3_SMALL, UNIVERSAL_2, UNIVERSAL_3_5_PRO};
use budget::Spend;
use bytes::Bytes;
use http_body_util::Full;
use tracing::Instrument as _;

static HEAR: Transcriber = Transcriber::new(&[UNIVERSAL_3_5_PRO, UNIVERSAL_2]);

async fn embed_and_hear(ai: &AiClient, audio_bytes: Bytes, spend: &Spend) {
    // Single-attempt batch embeddings (up to Embedding::MOST_TEXTS = 2,048 texts):
    let embedded = ai
        .embed(&TEXT_EMBEDDING_3_SMALL, &["first document", "second document"], spend)
        .await;
    if let Ok(answered) = embedded {
        let _rows: Vec<Vec<f32>> = answered.answer.into_rows();
    }

    // Streamed audio transcription (any http_body::Body<Data = Bytes> with exact size_hint):
    let max_len = Duration::from_secs(120);
    let _max_hold = HEAR.max_cost(max_len);
    let body = Full::new(audio_bytes);

    let span = tracing::info_span!("transcribe_meeting");
    let _heard = ai
        .transcribe(&HEAR, body, max_len, spend)
        .into_future()
        .instrument(span)
        .await;
}
```

### 6. Deterministic testing with `ai_client::fakes`

`AiClient::scripted` replaces only HTTP transport—real schema rewriting, hold sizing, budget enforcement, vendor windows, tool validation, and history persistence all still execute.

```rust
use ai_client::fakes::{InMemoryHistory, Reply, Script};
use ai_client::{AiClient, Prompt, LUNA};
use budget::fakes::FakeLedger;
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

#[derive(Serialize, JsonSchema)]
struct Ask {
    q: String,
}

#[derive(Deserialize, Serialize, JsonSchema, Debug, PartialEq)]
struct ReplyWord {
    word: String,
}

static ASK_WORD: Prompt<Ask, ReplyWord> = Prompt::new("ask-word", "Return one word.", &[LUNA], 64);

#[tokio::main]
async fn main() {
    let (clock, _ctrl) = Clock::manual(Time::UNIX_EPOCH);
    let (script, recorded) = Script::new()
        .on(&ASK_WORD, [Reply::answer(ReplyWord { word: "hello".into() })])
        .recording();

    let ai = AiClient::scripted(script, clock);
    let spend = FakeLedger::open().paying();

    let res = ai.json(&ASK_WORD, &Ask { q: "greet".into() }, &spend).await.unwrap();
    assert_eq!(res.answer, ReplyWord { word: "hello".into() });
    assert_eq!(recorded.inputs(&ASK_WORD).len(), 1);

    // For chat crash-resume tests, `InMemoryHistory::new().crashing_at(idx)` simulates a crash on append.
    let _history = InMemoryHistory::new().crashing_at(2);
}
```

## What it does not do

- **No blind retries:** At most one attempt per listed model plus one bounded repair ask showing the model its decode/validation error. No retries on `RetryAfter`, `embed`, `transcribe`, or `JevFirst` fallback.
- **No tokenizers or media decoders:** Byte counts serve as a conservative policy ceiling; `Picture` and `transcribe` do not parse PDF/image/audio container headers.
- **No streaming tokens:** `stream: false` is always enforced.
- **No environment-variable key loading or ad-hoc model strings:** Keys are passed explicitly via `Keys`; models are closed constants.
- **No remote JSON Schema `$ref` fetching:** Only local JSON Schema 2020-12 definitions are accepted.

## Companion crates

- [`ai-client-derive`](./derive/README.md) — `#[derive(Choices)]` procedural macro.
- [`budget`](../budget/README.md) — hold/settle money ledger required by every call.
- [`clock`](../clock/README.md) — deterministic wall-clock & stopwatch source for vendor windows and `.measuring`.
- [`attest`](../attest/README.md) — pair `Prompt::digest()` / `Check::digest()` with `ModelConfig::prompt_digest` to track answer currency.
