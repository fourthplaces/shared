//! The transcribing verb (design 7.5). Free until the hold: the list, the audio's length, the window and the key are
//! checked first. Then ONE paid attempt: one upload, one job, one receipt. There is no second model asked after an
//! error; the list is the vendor's own `speech_models` preference order inside that one job.

use std::sync::Arc;
use std::time::Duration;

use budget::{PaidRef, Spend, Usd};
use bytes::Bytes;
use http_body::Body;
use http_body_util::combinators::BoxBody;
use http_body_util::BodyExt;
use serde::{Deserialize, Serialize};

use crate::answer::{Answered, OurSide, TranscribeReason, Unanswered};
use crate::attempt::{attempt, Attempt, Ctx, Gone, Spec};
use crate::call::Watch;
use crate::client::{AiClient, Inner};
use crate::models::{Context, Model};
use crate::money::{audio_cost, hold_for_audio, CEILING};
use crate::vendor::{AudioBody, BodyFailed, Ending, TranscribeReply};

/// What the vendor said. `text` is never empty (an empty reply is `Unreadable`, so a file with no speech and a model
/// that failed to hear are both held out by the caller). Every field is the vendor's own.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Transcript {
    pub text: String,
    /// Exactly what the vendor reported (`language_code`), unmapped; `None` when it states none. Never read from
    /// the text.
    pub language: Option<String>,
    /// The vendor's own paragraphs; EMPTY when it gave none, never "no speech". Never guessed, never cut from `text`.
    pub segments: Vec<Segment>,
    /// Total duration of the submitted recording reported by the vendor (`audio_duration`), when stated.
    /// Callers compare this against their requested window to detect truncation loudly.
    #[serde(default)]
    pub audio_duration: Option<Duration>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Segment {
    pub start: Duration,
    pub end: Duration,
    pub text: String,
}

/// The models a recording is transcribed on, a const in the owning crate as `Prompt` is: a preference order the vendor runs the first of and falls back
/// by language only. Its own type so a writing model in the list is refused where the list is written (a const, a static), not at run time
/// after a caller has downloaded the audio, and so the three numbers a caller needs to ask the money before it fetches a file come from here and
/// are not copied (scout kept its own audio limit, rate and lease "until ai-client exports one").
pub struct Transcriber {
    models: &'static [Model],
    /// The first model on the list: the one a call's time limit and telemetry label are.
    lead: Model,
    /// The smallest body any listed model takes: one job serves the whole list, so the audio must fit every model on it.
    largest_body: u64,
    longest_secs: u64,
}

impl Transcriber {
    /// One or more models that can transcribe. An empty list, or a model that writes text, is a compile error in a const.
    pub const fn new(models: &'static [Model]) -> Self {
        let [lead, ..] = models else { panic!("a transcriber needs at least one model") };
        let mut largest_body = u64::MAX;
        let mut longest_secs = u64::MAX;
        let mut rest = models;
        while let [model, tail @ ..] = rest {
            match model.context() {
                Context::Audio { max_bytes, max_duration } => {
                    if max_bytes < largest_body {
                        largest_body = max_bytes;
                    }
                    if max_duration.as_secs() < longest_secs {
                        longest_secs = max_duration.as_secs();
                    }
                }
                Context::Tokens(_) | Context::NotApplicable => panic!("a model that cannot transcribe cannot be on a transcriber's list"),
            }
            rest = tail;
        }
        Transcriber { models, lead: *lead, largest_body, longest_secs }
    }

    /// The longest one `transcribe` call can run: one upload and one job run under ONE time limit, the lead model's (every transcriber const carries the
    /// same limit). It is what memo's `max_run` must cover for a job that makes one call.
    pub fn longest_call(&self) -> Duration {
        self.lead.give_up().duration()
    }

    /// The most audio every model on the list will hear: the smallest of their own maxima (36,000 s for both of today's). A longer `longest_audio` given to
    /// `transcribe` is cut to this, once, so the hold and the length the vendor is told to stop at agree.
    pub fn longest_audio(&self) -> Duration {
        Duration::from_secs(self.longest_secs)
    }

    /// What `transcribe` holds for `longest_audio` of audio: the dearest model's rate times the length (cut at `longest_audio()`), rounded up to the second. A caller
    /// asks its own money this before it downloads the file, so a recording it cannot afford is never fetched.
    pub fn max_cost(&self, longest_audio: Duration) -> Usd {
        audio_cost(self.models, longest_audio.min(self.longest_audio())).unwrap_or(CEILING)
    }
}

pub(crate) async fn call_transcribe<B>(client: &AiClient, job: &Transcriber, audio: B, longest_audio: Duration, spend: &Spend, watch: &Watch) -> Result<Answered<Transcript>, Unanswered<TranscribeReason>>
where
    B: Body<Data = Bytes> + Send + Sync + 'static,
{
    let mut gone = Gone::new();
    let ctx = Ctx { client, spend, gone: &gone, watch };
    let end = hear(&ctx, job, audio, longest_audio).await;
    gone.finish();
    end
}

fn ended(reason: TranscribeReason, receipts: Vec<PaidRef>) -> Result<Answered<Transcript>, Unanswered<TranscribeReason>> {
    Err(Unanswered::new(reason, receipts))
}

async fn hear<B>(ctx: &Ctx<'_>, job: &Transcriber, audio: B, longest_audio: Duration) -> Result<Answered<Transcript>, Unanswered<TranscribeReason>>
where
    B: Body<Data = Bytes> + Send + Sync + 'static,
{
    let inner = ctx.client.inner();
    let receipts: Vec<PaidRef> = Vec::new();
    let (models, lead) = (job.models, &job.lead);
    // The caller states the longest it will pay for; a zero is no stated length, and the hold would be nothing.
    if longest_audio.is_zero() {
        return ended(TranscribeReason::OnOurSide(OurSide::NO_LENGTH_STATED), receipts);
    }
    // Cut once, here: the hold is sized on this and the vendor is told to stop at this, so the money held and the audio heard agree. A longer
    // stated length used to be held at the model's maximum but sent to the vendor as stated.
    let at_most = longest_audio.min(job.longest_audio());
    // The length comes from the body's own exact size hint: the vendor is sent `content-length` from it, and the empty
    // and too-big cases are refused here for free instead of after an upload. The body is never polled.
    let Some(len) = audio.size_hint().exact() else {
        return ended(TranscribeReason::OnOurSide(OurSide::AUDIO_NO_LENGTH), receipts);
    };
    if len == 0 {
        return ended(TranscribeReason::OnOurSide(OurSide::AUDIO_EMPTY), receipts);
    }
    if len > job.largest_body {
        return ended(TranscribeReason::InputTooBig, receipts);
    }
    if inner.windows.assemblyai.is_shut() {
        return ended(TranscribeReason::OnOurSide(OurSide::WINDOW_SHUT), receipts);
    }
    let http = match inner.hearer.ready() {
        Ok(http) => http,
        Err(why) => return ended(TranscribeReason::OnOurSide(why), receipts),
    };
    let Ok(hold) = hold_for_audio(models, at_most) else {
        return ended(TranscribeReason::OnOurSide(OurSide::HOLD_UNSIZED), receipts);
    };

    // `map_err` and nothing else: it forwards the exact length that becomes `content-length`. `map_frame` does not
    // (http-body-util 0.1.5), so the body would go out chunked with no total. That is also why `Data` is pinned to
    // `Bytes` and not `Into<Bytes>`. The cause is dropped on purpose: a store's error can carry an address or a path,
    // and only whose fault it was matters, which `BodyFailed` says.
    let body: AudioBody = BoxBody::new(audio.map_err(|_dropped| BodyFailed));
    let hearer = Arc::clone(&inner.hearer);
    ctx.watch.started(1);
    // The list is one job, so the time limit and the telemetry label are the lead model's; every transcriber const
    // carries the same limit.
    let made = attempt(ctx, Spec { vendor: lead.vendor(), model: *lead, give_up: lead.give_up(), hold, operation: "transcribe", asked: None, answerer: None, request: 1 }, move || async move {
        hearer.send(http, models, body, at_most).await
    })
    .await;

    let end = finish_hearing(inner, lead, receipts, made);
    ctx.watch.ended(1, &end);
    end
}

/// What the paid attempt came to, as an ending. Written apart from the attempt so the observer is told once, for every way it can end.
fn finish_hearing(inner: &Inner, lead: &Model, mut receipts: Vec<PaidRef>, made: Attempt<TranscribeReply>) -> Result<Answered<Transcript>, Unanswered<TranscribeReason>> {
    match made {
        Attempt::Refused(stop) => ended(stop.into_transcribe_reason(), receipts),
        Attempt::Lost => ended(TranscribeReason::OnOurSide(OurSide::ATTEMPT_LOST), receipts),
        Attempt::Failed { ending, paid_ref } => {
            receipts.push(paid_ref);
            match ending {
                Ending::World => ended(TranscribeReason::RetryAfter, receipts),
                Ending::Unreadable => ended(TranscribeReason::Unreadable, receipts),
                // No AssemblyAI status says "too big" (a 413 is an unrecognised status, design 7.5), so nothing here
                // builds this; the shared `Ending` has the arm and a match with no `_` has to name it.
                Ending::TooBig => ended(TranscribeReason::InputTooBig, receipts),
                Ending::Ours { why, shut } => {
                    if shut {
                        inner.windows.assemblyai.shut(&inner.clock);
                    }
                    tracing::error!(name: "ai_client.account", vendor = lead.vendor().label(), why = why.words());
                    ended(TranscribeReason::OnOurSide(why), receipts)
                }
                Ending::Cancelled => ended(TranscribeReason::BudgetStopped(budget::Stopped::Cancelled), receipts),
            }
        }
        Attempt::Replied { reply, paid_ref } => {
            receipts.push(paid_ref);
            // A model that is not on our list ran the job: the row stays (its cost settled as unknown) and the call ends,
            // because `answered_by` must be a model the caller listed.
            let Some(served) = reply.served_by else {
                return ended(TranscribeReason::OnOurSide(OurSide::SERVED_ANOTHER_MODEL), receipts);
            };
            // Whether a silent file comes back empty or with invented words is probe T5; until it is read, an empty
            // text is the caller's to hold out, never an empty `Transcript`.
            if reply.transcript.text.is_empty() {
                return ended(TranscribeReason::Unreadable, receipts);
            }
            Ok(Answered::new(reply.transcript, served, receipts))
        }
    }
}
