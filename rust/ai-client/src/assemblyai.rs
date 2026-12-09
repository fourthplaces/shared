//! AssemblyAI, the transcribing vendor (design 6.4). Private: nothing here leaves the crate. One call is one upload,
//! one job for the whole model list, a poll, and the paragraphs. `classify` is the only place a status code is read,
//! `failed` is the only place what a failed request costs is decided, and no vendor sentence is kept: a job error can
//! echo the upload address.

use std::time::Duration;

use async_trait::async_trait;
use budget::{FailCost, NotActedOn, Usd};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde_json::{json, Map, Value};

use crate::answer::OurSide;
use crate::http::{self, AuthedHttp, Http, NoReply, TransferFailed, UploadFailed};
use crate::models::{Billing, Model};
use crate::money::{audio_micro, Bill};
use crate::transcribe::{Segment, Transcript};
use crate::vendor::{AudioBody, Ending, RequestFailed, TranscribeReply, Hearer};

const BASE: &str = "https://api.assemblyai.com/v2";

/// The docs give no interval; a transcription takes minutes, so a few seconds loses nothing.
const POLL: Duration = Duration::from_secs(3);

/// An upload's reply and a submit's reply are one small object.
const SMALL_REPLY: usize = 64 * 1024;

/// A finished transcript carries every word with its timing; a 10 h one is about 10 to 15 MB (derived, not
/// measured). Over this is `Garbled`.
const TRANSCRIPT_REPLY: usize = 64 * 1024 * 1024;

/// The one failure this vendor documents as unbilled: a job it ended as `error`. Carried from the vendor fact sheet,
/// not re-read. It is the only proof that makes a zero here (design 6.4): a status code never does.
pub(crate) const FAILED_JOB_FREE: NotActedOn = NotActedOn::documented(
    "assemblyai",
    "assemblyai.com/docs/billing-and-pricing: \"If a request errors, you aren't charged for it.\"",
);

/// What this vendor's failed request came to. Module-private vocabulary: the other vendors have their own, so none
/// of them carries a case it can never receive. There is no `NotSent`: `Hearer::ready` hands `send` the keyed
/// client, so a transcriber that is not ready cannot reach it.
#[derive(Debug)]
pub(crate) enum Fault {
    NoReply(NoReply),
    /// A paid upload went out and OUR audio body ended in an error. Not the world's: a retry cannot fix our store.
    BodyFailed,
    /// A 2xx whose body is not the vendor's shape, a reply over its cap, or an unknown job status.
    Garbled,
    Status { code: u16 },
    /// The job's status is `error`.
    JobFailed,
    /// The job finished and is billed, and then the paragraphs fetch failed (design Q33). Because
    /// AssemblyAI states no dollar figure on the wire, `failed()` settles this as `FailCost::unknown()`
    /// rather than booking a locally estimated list price as a vendor-stated invoice.
    ParagraphsFailed { ending: Ending },
}

impl From<NoReply> for Fault {
    fn from(no_reply: NoReply) -> Fault {
        Fault::NoReply(no_reply)
    }
}

impl From<TransferFailed> for Fault {
    fn from(failed: TransferFailed) -> Fault {
        match failed {
            TransferFailed::NoReply(no_reply) => Fault::NoReply(no_reply),
            TransferFailed::TooLarge => Fault::Garbled,
        }
    }
}

impl From<UploadFailed> for Fault {
    fn from(failed: UploadFailed) -> Fault {
        match failed {
            UploadFailed::Transfer(transfer) => transfer.into(),
            UploadFailed::BodyFailed => Fault::BodyFailed,
        }
    }
}

/// `None` is a process with no transcription (a private world): every call ends `OnOurSide` before any hold. The
/// scripted transcriber under `fakes` builds its client here too, so "not ready" means the same thing in both.
pub(crate) fn authed(key: Option<&str>, api: Http, upload: Http) -> Result<AuthedHttp, OurSide> {
    let Some(key) = key else { return Err(OurSide::NO_TRANSCRIPTION_KEY) };
    let (Http::Ready(api), Http::Ready(upload)) = (api, upload) else { return Err(OurSide::NO_HTTP_CLIENT) };
    match http::bare(key) {
        Some(auth) => Ok(AuthedHttp { api, upload, auth }),
        None => Err(OurSide::KEY_REFUSED),
    }
}

pub(crate) struct AssemblyAi {
    setup: Result<AuthedHttp, OurSide>,
}

impl AssemblyAi {
    pub(crate) fn new(key: Option<&str>, api: Http, upload: Http) -> AssemblyAi {
        AssemblyAi { setup: authed(key, api, upload) }
    }
}

#[async_trait]
impl Hearer for AssemblyAi {
    fn ready(&self) -> Result<AuthedHttp, OurSide> {
        match &self.setup {
            Ok(http) => Ok(http.clone()),
            Err(why) => Err(*why),
        }
    }

    async fn send(&self, http: AuthedHttp, models: &'static [Model], audio: AudioBody, at_most: Duration) -> Result<TranscribeReply, RequestFailed> {
        exchange(&http, models, audio, at_most).await.map_err(failed)
    }
}

/// The scripted transcriber calls this too, so a scripted fault is sorted exactly as a real one. The vendor's proof
/// stays in the vendor's file: a job it ended as `error` is free by its own quoted sentence, and everything else
/// (including `ParagraphsFailed`, where the vendor states no dollar figure on the wire) stays `unknown`, the
/// money-safe direction so a locally estimated list price never masquerades as a provider-stated invoice.
pub(crate) fn failed(fault: Fault) -> RequestFailed {
    let cost = match &fault {
        Fault::JobFailed => FailCost::not_acted_on(FAILED_JOB_FREE),
        Fault::NoReply(NoReply::Hung | NoReply::Dropped)
        | Fault::BodyFailed
        | Fault::Garbled
        | Fault::Status { .. }
        | Fault::ParagraphsFailed { .. } => FailCost::unknown(),
    };
    RequestFailed { ending: classify(&fault), cost }
}

fn classify(fault: &Fault) -> Ending {
    match fault {
        Fault::NoReply(NoReply::Hung | NoReply::Dropped) => Ending::World,
        Fault::Garbled | Fault::JobFailed => Ending::Unreadable,
        Fault::BodyFailed => Ending::Ours { why: OurSide::AUDIO_SOURCE_FAILED, shut: false },
        Fault::Status { code } => match *code {
            // 429 is the world's because the vendor's paid concurrency queues rather than rejects (carried from the
            // vendor fact sheet; no 429 has been seen, and an empty account answering 429 would move this row).
            429 | 408 | 500..=599 => Ending::World,
            401 => Ending::Ours { why: OurSide::KEY_REFUSED, shut: true },
            // The upload and the job must use keys of one project, so a 403 is a setup fault, but not a reason to stop
            // transcribing for everyone.
            403 => Ending::Ours { why: OurSide::ACCESS_REFUSED, shut: false },
            400 | 422 => Ending::Ours { why: OurSide::AUDIO_REJECTED, shut: false },
            // A status no source says the world caused stops loudly. 413 is here too: no source ties it to this vendor.
            _ => Ending::Ours { why: OurSide::UNRECOGNISED_STATUS, shut: false },
        },
        Fault::ParagraphsFailed { ending, .. } => *ending,
    }
}

async fn exchange(http: &AuthedHttp, models: &'static [Model], audio: AudioBody, at_most: Duration) -> Result<TranscribeReply, Fault> {
    let upload_url = upload(http, audio).await?;
    let id = submit(http, &upload_url, models, at_most).await?;
    let done = poll(http, &id).await?;

    let served_by = done
        .get("speech_model_used")
        .and_then(Value::as_str)
        .and_then(|slug| models.iter().find(|m| m.slug() == slug).copied());
    let raw_duration = done.get("audio_duration");
    let billed = billed(served_by, raw_duration);
    let audio_duration = raw_duration
        .and_then(Value::as_f64)
        .filter(|secs| secs.is_finite() && *secs >= 0.0)
        .map(Duration::from_secs_f64);
    // The job finished and may be billed; if the paragraphs fetch fails, `ParagraphsFailed` settles
    // `FailCost::unknown()` so we never stamp a list estimate as a provider-stated invoice.
    let segments = match paragraphs(http, &id).await {
        Ok(segments) => segments,
        Err(inner) => return Err(Fault::ParagraphsFailed { ending: classify(&inner) }),
    };

    let cost = match billed {
        Some(usd) => Bill::listed(usd),
        None => Bill::unknown(),
    };
    let text = done.get("text").and_then(Value::as_str).unwrap_or("").to_owned();
    let language = done.get("language_code").and_then(Value::as_str).map(str::to_owned);
    Ok(TranscribeReply {
        served_by,
        transcript: Transcript { text, language, segments, audio_duration },
        cost,
    })
}

/// The bytes go up exactly as the caller's body states them: its exact length becomes `content-length`, so the vendor
/// never sees chunked encoding. A body that ends in an error fails the request, whatever the vendor says.
async fn upload(http: &AuthedHttp, audio: AudioBody) -> Result<String, Fault> {
    let request = http
        .upload
        .post(format!("{BASE}/upload"))
        .header(AUTHORIZATION, http.auth.clone())
        .header(CONTENT_TYPE, "application/octet-stream")
        .body(reqwest::Body::wrap(audio));
    let (code, bytes) = http::send_upload(request, SMALL_REPLY).await?;
    text_field(&read_ok(code, &bytes)?, "upload_url")
}

async fn submit(http: &AuthedHttp, upload_url: &str, models: &[Model], at_most: Duration) -> Result<String, Fault> {
    let slugs: Vec<&str> = models.iter().map(Model::slug).collect();
    // Language detection is what lets the vendor fall back to the list's next model for a language the first does not
    // cover; multichannel is sent off because the docs do not state its default. `to_string` on a `Value` cannot fail.
    // The hold was sized on `at_most`, so the vendor is told to stop there. Rounded UP to a millisecond so a stated
    // length is never sent as zero. Whether the vendor also stops BILLING there is not documented (its billing page
    // says "the duration of the submitted audio or video file"), so the settle still reads the finished job's own
    // `audio_duration`: a job billed past the hold is an overrun that budget records, never a hidden one.
    let end_ms = u64::try_from(at_most.as_nanos().div_ceil(1_000_000)).unwrap_or(u64::MAX); // standard: AssemblyAI API reference, "Submit transcript", audio_end_at ("The point in time, in milliseconds, to stop transcribing in your media file")
    let body = json!({ "audio_url": upload_url, "speech_models": slugs, "language_detection": true, "multichannel": false, "audio_end_at": end_ms });
    let request = http
        .api
        .post(format!("{BASE}/transcript"))
        .header(AUTHORIZATION, http.auth.clone())
        .header(CONTENT_TYPE, "application/json")
        .body(body.to_string().into_bytes());
    let (code, bytes) = http::send_capped(request, SMALL_REPLY).await?;
    text_field(&read_ok(code, &bytes)?, "id")
}

/// Ends at the attempt's own time limit if the job never finishes: that limit is the only one, so no count is kept.
async fn poll(http: &AuthedHttp, id: &str) -> Result<Map<String, Value>, Fault> {
    let url = format!("{BASE}/transcript/{id}");
    loop {
        tokio::time::sleep(POLL).await;
        let request = http.api.get(&url).header(AUTHORIZATION, http.auth.clone());
        let (code, bytes) = http::send_capped(request, TRANSCRIPT_REPLY).await?;
        let root = read_ok(code, &bytes)?;
        match root.get("status").and_then(Value::as_str) { // standard: AssemblyAI API reference, "Get transcript", status (queued, processing, completed, error)
            Some("completed") => return Ok(root),
            Some("queued" | "processing") => {}
            Some("error") => return Err(Fault::JobFailed),
            _ => return Err(Fault::Garbled),
        }
    }
}

/// The vendor's own paragraphs are the segments. Never cut from `text`.
async fn paragraphs(http: &AuthedHttp, id: &str) -> Result<Vec<Segment>, Fault> {
    let request = http.api.get(format!("{BASE}/transcript/{id}/paragraphs")).header(AUTHORIZATION, http.auth.clone());
    let (code, bytes) = http::send_capped(request, TRANSCRIPT_REPLY).await?;
    let root = read_ok(code, &bytes)?;
    let Some(list) = root.get("paragraphs").and_then(Value::as_array) else { return Err(Fault::Garbled) };
    list.iter().map(segment).collect()
}

/// `start` and `end` are read as milliseconds (the vendor fact sheet; the probe record kept the key names only).
fn segment(paragraph: &Value) -> Result<Segment, Fault> {
    let text = paragraph.get("text").and_then(Value::as_str);
    let start = paragraph.get("start").and_then(Value::as_u64);
    let end = paragraph.get("end").and_then(Value::as_u64);
    let (Some(text), Some(start), Some(end)) = (text, start, end) else { return Err(Fault::Garbled) };
    Ok(Segment { start: Duration::from_millis(start), end: Duration::from_millis(end), text: text.to_owned() })
}

/// The finished job's own duration (whole seconds, as the probe saw it) at the rate of the model it says it used. A
/// missing or fractional duration, a model that is not on the list or a zero is `None`, never free: the hold stays
/// counted instead of the money going invisible.
fn billed(served_by: Option<Model>, duration: Option<&Value>) -> Option<Usd> {
    let model = served_by?;
    let seconds = duration?.as_u64()?;
    let Billing::PerAudioHour(rate) = model.billing() else { return None };
    match audio_micro(seconds, rate.per_hour()) {
        Ok(usd) if usd != Usd::ZERO => Some(usd),
        _ => None,
    }
}

/// A 2xx whose body is a JSON object. Any other status is reduced to its number: the body is vendor text and can echo
/// the upload address, so it is dropped unread.
fn read_ok(code: u16, bytes: &[u8]) -> Result<Map<String, Value>, Fault> {
    if !(200..300).contains(&code) {
        return Err(Fault::Status { code });
    }
    match serde_json::from_slice::<Value>(bytes) {
        Ok(Value::Object(root)) => Ok(root),
        _ => Err(Fault::Garbled),
    }
}

fn text_field(root: &Map<String, Value>, key: &str) -> Result<String, Fault> {
    match root.get(key).and_then(Value::as_str) {
        Some(text) => Ok(text.to_owned()),
        None => Err(Fault::Garbled),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use budget::{CallCost, Price};
    use serde_json::json;

    #[test]
    fn assemblyai_list_pricing_and_paragraphs_failure_are_honest() {
        let raw_secs = json!(3600);
        let Some(usd) = billed(Some(crate::models::UNIVERSAL_2), Some(&raw_secs)) else {
            panic!("universal-2 hourly rate");
        };
        let bill = Bill::listed(usd);
        let Ok(price) = Price::new(usd) else {
            panic!("positive price");
        };
        assert_eq!(bill.call(), CallCost::at_price(price));
        assert_ne!(bill.call(), CallCost::stated(usd));

        let req_failed = failed(Fault::ParagraphsFailed { ending: Ending::World });
        assert_eq!(req_failed.cost, FailCost::unknown());
    }
}
