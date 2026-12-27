//! ai-client: typed model calls through the caller's budget. Design:
//! `docs/plans/v2/design/2026-10-06-ai-client.md` (rev 11), as reshaped by the surface in `ai-client-surface/API-PAGE.md` (2026-10-20).
//!
//! One style for every job: `ai.<verb>(&JOB, input, .., &spend)` returns a [`Call`], options are chain steps, and `.await` pays. A job is a const the
//! owner of the text writes. `&Spend` is last and required, so no `Spend` means no paid call: it does not compile.
//! - [`AiClient::json`]: a paid model writes a short typed answer. The caller's crate says which models. A [`Picture`] is an input like any other:
//!   the page is a field of the one request. `.validate(f)` is the caller's check over the decoded answer, repaired and moved on from like a reply that did not decode.
//! - [`AiClient::decide`]: Jev picks one of a few options, used only when a cut measured for that exact
//!   check says it may; otherwise the check's own fallback answers.
//! - [`AiClient::transcribe`]: a recording in as any `http_body::Body` with an exact length, a [`Transcript`] out, on a [`Transcriber`] const.
//! - [`AiClient::chat`]: the same call run for several steps. The caller keeps the conversation in a [`History`] of its own and adds [`Tool`]s with `.tool(t)`; the arguments a
//!   model writes are checked against the tool's schema before anything runs.
//! - [`AiClient::embed`]: texts in, one vector each out, in order. ONE paid attempt; an embedding model is its own type ([`Embedding`]) and cannot be put in a prompt.

// The derive writes `::ai_client::..`; this lets it be used inside this crate too.
extern crate self as ai_client;

mod answer;
mod anthropic;
mod assemblyai;
mod attempt;
mod cached;
mod call;
mod call_starts;
mod chat;
mod check;
mod client;
mod counters;
mod decide;
mod digest;
#[cfg(test)]
mod direct_tests;
mod embed;
#[cfg(feature = "fakes")]
pub mod fakes;
mod http;
mod json;
mod layout;
mod models;
mod money;
mod openai;
mod openrouter;
mod picture;
mod prompt;
mod router;
mod schema;
mod seal;
mod span;
mod tool;
mod transcribe;
mod typesafe;
mod vendor;
mod windows;

pub use answer::{Answered, Declined, EmbedReason, JobReason, OurSide, Reason, TranscribeReason, Trouble, Unanswered};
pub use cached::Cached;
pub use call::{Call, CallEvent, Job, Observer, Written};
pub use call_starts::CallStarts;
pub use chat::{ChatOptions, ChatPrompt, ChatReason, History, HistoryFailed, Message};
pub use check::{Check, Choices, Record};
pub use client::{AiClient, Keys};
pub use embed::Vectors;
pub use layout::as_written;
pub use models::{Embedding, GiveUp, Maker, Model, Rates, HAIKU_5_5, LUNA, MERCURY_2_5, SOLAR_MINI_4_5, SONNET_5_5, TEXT_EMBEDDING_3_SMALL, UNIVERSAL_2, UNIVERSAL_3_5_PRO};
pub use picture::{ImageFormat, Picture};
pub use prompt::{Asked, Prompt, QuoteRefused, SameMaker};
pub use tool::{SchemaRefused, Tool, ToolArguments, ToolDefinition, ToolFailed, ValidArguments};
pub use transcribe::{Segment, Transcriber, Transcript};

/// What the `Choices` derive's expansion names. Not for callers: it is the one door the derive uses, so the
/// trait's plumbing is not part of the surface.
#[doc(hidden)]
pub mod __ai_client {
    /// Only `#[derive(Choices)]` implements this. It is public so the derive's expansion can name it, and hidden
    /// so nobody else does.
    pub trait Sealed {}
    pub use crate::check::ChoiceOption;
    pub use schemars;
    pub use serde;
}

pub use ai_client_derive::Choices;
