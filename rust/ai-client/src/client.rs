use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use budget::Spend;
use bytes::Bytes;
use clock::Clock;
use http_body::Body;
use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::Serialize;

use crate::assemblyai::AssemblyAi;
use crate::call::{erase, Call, Chat, Decide, Embed, Json, Transcribe, Watch};
use crate::call_starts::CallStarts;
use crate::chat::{self, ChatPrompt, History};
use crate::check::{Check, Choices};
use crate::counters::Counters;
use crate::decide;
use crate::embed;
use crate::http::Http;
use crate::json;
use crate::models::Embedding;
use crate::prompt::{Asked, Prompt};
use crate::router::Router;
use crate::transcribe::{self, Transcriber};
use crate::typesafe::TypeSafe;
use crate::vendor::{Decider, Embedder, Hearer, Writer};
use crate::windows::Windows;

/// Everything one process shares: the vendors, their shut windows, the measuring counts and the clock.
pub(crate) struct Inner {
    pub(crate) router: Option<Router>,
    pub(crate) writer: Arc<dyn Writer>,
    pub(crate) embedder: Arc<dyn Embedder>,
    pub(crate) decider: Arc<dyn Decider>,
    pub(crate) hearer: Arc<dyn Hearer>,
    pub(crate) windows: Windows,
    pub(crate) counters: Counters,
    pub(crate) clock: Clock,
}

/// The keys a process holds, named so three strings cannot be passed in the wrong order. No `Default`: every field is written, and `None` is said.
/// `typesafe: None` is a process that never asks Jev (a measured check then ends `OnOurSide`, free, and a check still measuring is answered by its
/// fallback), and `assemblyai: None` one that transcribes nothing: `transcribe` then ends `OnOurSide`, free, before any hold. The writer's key
/// stays required: a process that writes nothing builds `AiClient::without_keys`. `Debug` prints no key.
pub struct Keys<'a> {
    pub openrouter: &'a str,
    pub typesafe: Option<&'a str>,
    pub assemblyai: Option<&'a str>,
}

impl fmt::Debug for Keys<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Keys")
            .field("openrouter", &"[redacted]")
            .field("typesafe", &self.typesafe.map(|_| "[redacted]"))
            .field("assemblyai", &self.assemblyai.map(|_| "[redacted]"))
            .finish()
    }
}

/// The process: keys, vendors, shut windows, and the five verbs. Send + Sync, cheap clone (an Arc inside); one per process.
///
/// Every verb reads the same: `ai.<verb>(&JOB, input, .., &spend)` returns a [`Call`], options are chain steps, and `.await` pays. `&Spend` is the last
/// argument and is required, so a paid call with no money does not compile; it is the caller's allowance for the unit of work, bound per call because a
/// boot-time bind "would seal every later call" under one capped `Spend`.
#[derive(Clone)]
pub struct AiClient {
    inner: Arc<Inner>,
    /// Per-instance gate: open by default; `with_call_starts` swaps it without touching the shared backend.
    call_starts: CallStarts,
}

impl AiClient {
    /// Cannot fail. Reads no env and checks no date. A key that cannot be sent (a newline or BOM in a header) or is refused is
    /// `OnOurSide` at the first call: the request is built BEFORE the hold, so one that cannot leave books nothing.
    pub fn new(keys: Keys<'_>, clock: Clock) -> AiClient {
        let http = Http::build();
        let router = Router::new(Some(keys.openrouter), http.clone());
        let decider: Arc<dyn Decider> = Arc::new(TypeSafe::new(keys.typesafe, http.clone()));
        let hearer: Arc<dyn Hearer> = Arc::new(AssemblyAi::new(keys.assemblyai, http, Http::build_upload()));
        AiClient::from_router(router, decider, hearer, clock)
    }

    /// A client that asks nobody: a call that needs a vendor ends `OnOurSide`, free, before any hold. For a process that runs commands that pay
    /// nothing, where five sites used to invent a key string, and a call made with a made-up key reaches the vendor and shuts its window.
    pub fn without_keys(clock: Clock) -> AiClient {
        let http = Http::build();
        let router = Router::new(None, http.clone());
        let decider: Arc<dyn Decider> = Arc::new(TypeSafe::new(None, http.clone()));
        let hearer: Arc<dyn Hearer> = Arc::new(AssemblyAi::new(None, http, Http::build_upload()));
        AiClient::from_router(router, decider, hearer, clock)
    }

    /// Routes `openai/*` models (`LUNA`, `TEXT_EMBEDDING_3_SMALL`, etc.) directly to OpenAI
    /// (`api.openai.com`) instead of OpenRouter while keeping OpenRouter as the fallback for all
    /// other models. Additive and non-breaking: `Keys` stays unchanged, and chaining with
    /// `with_direct_anthropic` enables both direct providers on the same client.
    pub fn with_direct_openai(self, key: &str) -> AiClient {
        let Some(router) = &self.inner.router else {
            return self;
        };
        let next = router.with_direct_openai(key);
        let mut client = AiClient::from_router(
            next,
            Arc::clone(&self.inner.decider),
            Arc::clone(&self.inner.hearer),
            self.inner.clock.clone(),
        );
        client.call_starts = self.call_starts;
        client
    }

    /// Routes `anthropic/*` models (`HAIKU_5_5`, `SONNET_5_5`, etc.) directly to Anthropic
    /// (`api.anthropic.com`) instead of OpenRouter while keeping OpenRouter as the fallback for
    /// all other models. Additive and non-breaking: `Keys` stays unchanged, and chaining with
    /// `with_direct_openai` enables both direct providers on the same client.
    pub fn with_direct_anthropic(self, key: &str) -> AiClient {
        let Some(router) = &self.inner.router else {
            return self;
        };
        let next = router.with_direct_anthropic(key);
        let mut client = AiClient::from_router(
            next,
            Arc::clone(&self.inner.decider),
            Arc::clone(&self.inner.hearer),
            self.inner.clock.clone(),
        );
        client.call_starts = self.call_starts;
        client
    }

    pub(crate) fn from_router(router: Router, decider: Arc<dyn Decider>, hearer: Arc<dyn Hearer>, clock: Clock) -> AiClient {
        let shared = Arc::new(router.clone());
        let writer: Arc<dyn Writer> = shared.clone();
        let embedder: Arc<dyn Embedder> = shared;
        AiClient {
            inner: Arc::new(Inner {
                router: Some(router),
                writer,
                embedder,
                decider,
                hearer,
                windows: Windows::new(),
                counters: Counters::default(),
                clock,
            }),
            call_starts: CallStarts::default(),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_router(router: Router, clock: Clock) -> AiClient {
        let http = Http::build();
        let decider: Arc<dyn Decider> = Arc::new(TypeSafe::new(None, http.clone()));
        let hearer: Arc<dyn Hearer> = Arc::new(AssemblyAi::new(None, http, Http::build_upload()));
        AiClient::from_router(router, decider, hearer, clock)
    }

    #[cfg(any(test, feature = "fakes"))]
    pub(crate) fn from_vendors(writer: Arc<dyn Writer>, embedder: Arc<dyn Embedder>, decider: Arc<dyn Decider>, hearer: Arc<dyn Hearer>, clock: Clock) -> AiClient {
        AiClient {
            inner: Arc::new(Inner { router: None, writer, embedder, decider, hearer, windows: Windows::new(), counters: Counters::default(), clock }),
            call_starts: CallStarts::default(),
        }
    }

    /// Returns a new `AiClient` that gates every paid model attempt through `starts`. The backend
    /// (vendors, windows, counters, clock) is shared with `self`; only the gate is replaced. Clones
    /// of the returned client inherit the gate.
    pub fn with_call_starts(&self, starts: CallStarts) -> AiClient {
        AiClient { inner: Arc::clone(&self.inner), call_starts: starts }
    }

    pub(crate) fn inner(&self) -> &Inner {
        &self.inner
    }

    pub fn call_starts(&self) -> &CallStarts {
        &self.call_starts
    }

    /// A paid model writes a short typed answer. The models are the prompt's, in its order; the first that answers
    /// wins. One attempt per model, plus at most one repair ask to the same model when its reply would not decode; no other
    /// retry: a caller that loops on `RetryAfter` pays each time. `I` is any `Serialize + JsonSchema` type, or a [`Picture`](crate::Picture): the same
    /// asking with the page attached to the request, and a page over its size limit is `InputTooBig`, free, and an empty page is `OnOurSide`. A page is held
    /// at a declared bound of input tokens, not at its bytes.
    ///
    /// `.validate(f)` adds the caller's check over the decoded answer, repaired and moved on from like a reply that did not decode.
    pub fn json<'a, I, O>(&'a self, job: &'a Prompt<I, O>, input: &'a I, spend: &'a Spend) -> Call<'a, Json<O>>
    where
        I: Asked,
        O: DeserializeOwned + JsonSchema + Send,
    {
        Call::new(erase(move |plumbing| {
            Box::pin(async move { json::run(self, job, input, spend, plumbing.validate.as_deref(), &Watch::new(plumbing.observer)).await })
        }))
    }

    /// Measuring: always uses the fallback.
    /// Measured: uses calibrated choices from Jev (only if record matches and probability exceeds cut), and falls back for ordinary outage.
    /// JevFirst: honors any valid Jev pick and falls back only on Jev unavailability (account problems, vendor outages, missing key).
    /// Fixed answers are free; fallback prompts are paid. Money problems (`OutOfMoney`, `BudgetStopped`) end the call before fallback. Text only: Jev reads no pictures.
    pub fn decide<'a, I, C>(&'a self, job: &'a Check<I, C>, input: &'a I, spend: &'a Spend) -> Call<'a, Decide<C>>
    where
        I: Serialize + JsonSchema + Sync + 'static,
        C: Choices,
    {
        Call::new(erase(move |plumbing| Box::pin(async move { decide::call_decide(self, job, input, spend, &Watch::new(plumbing.observer)).await })))
    }

    /// Texts in, one vector each out, in the order given. The same endings as the other verbs (money is an ending, never a failure; a retry pays again) with the
    /// arms an embedding can really end in: no `Declined`, since nothing is asked to be written, and no `AnswerTooBig`, since nothing is cut. ONE paid attempt and
    /// ONE receipt for the whole list; the hold is the input's bytes at the model's input rate (a token is never less than one byte), and the vendor is told not
    /// to keep the text. The list may not be empty, hold an empty text, hold more texts than one call takes or a text over the model's longest.
    pub fn embed<'a>(&'a self, job: &'a Embedding, texts: &'a [&'a str], spend: &'a Spend) -> Call<'a, Embed> {
        Call::new(erase(move |plumbing| Box::pin(async move { embed::call_embed(self, job, texts, spend, &Watch::new(plumbing.observer)).await })))
    }

    /// A recording in as any `http_body::Body` with an exact length, a `Transcript` out. `longest_audio` is the longest the
    /// caller will pay to hear: it is cut once at the transcriber's own `longest_audio()`, the hold is that times the dearest rate, and the vendor is
    /// told to stop there, so a longer file is heard only up to it. A zero `longest_audio` is `OnOurSide`, free. ONE paid attempt and ONE
    /// receipt: one upload, one job for the whole list, polled until it ends. The list is a preference order: the
    /// vendor runs the first and falls back by language only. No second try on an error and no job handle.
    /// Same endings as `embed`.
    ///
    /// The body is read ONCE and must state its exact length (`size_hint().exact()`). A body that is not the whole
    /// file must end in an `Err` BEFORE its last frame, never in a clean end: a longer body is cut at its declared
    /// length without a word, and an error after the last byte is never read. A retry is the caller opening a fresh
    /// body (memo running the job again) and paying again; a crash mid-call pays again until durable steps land
    /// (GitHub issue #605).
    pub fn transcribe<'a, B>(&'a self, job: &'a Transcriber, audio: B, longest_audio: Duration, spend: &'a Spend) -> Call<'a, Transcribe>
    where
        B: Body<Data = Bytes> + Send + Sync + 'static,
    {
        Call::new(erase(move |plumbing| {
            Box::pin(async move { transcribe::call_transcribe(self, job, audio, longest_audio, spend, &Watch::new(plumbing.observer)).await })
        }))
    }

    /// A chat: the same call run for several steps. The caller's `History` is its table for the conversation; each message is written there before anything acts on it, so
    /// the same line run again after a crash carries on from the rows. Tools are added with `.tool(t)`; the model asks for them, ai-client checks the arguments against the
    /// schema, runs them, and asks again, up to the prompt's `max_requests`, the last of which goes out with the tools barred. Text only: a stored message is JSON.
    /// `.validate(f)` reads a FINAL answer only, and a stored final answer again on a restart.
    pub fn chat<'a, I, O, H>(&'a self, job: &'a ChatPrompt<I, O>, history: &'a H, spend: &'a Spend) -> Call<'a, Chat<O>>
    where
        I: Serialize + JsonSchema + Sync,
        O: DeserializeOwned + JsonSchema + Send,
        H: History,
    {
        Call::new(erase(move |plumbing| Box::pin(async move { chat::run(self, job, history, spend, plumbing).await })))
    }
}
