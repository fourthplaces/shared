//! TypeSafe, "Jev", the deciding vendor (design 6.2). Private. `classify` is the only place a status code or an
//! error field is read, `failed` is the only place what a failed request costs is decided, and `classify` follows one
//! rule: a WORLD failure means a retry elsewhere could succeed, so the
//! fallback answers; something WE own being wrong means another model would not fix it, so the call ends.

use async_trait::async_trait;
use budget::FailCost;
use reqwest::header::HeaderValue;
use serde_json::{json, Map, Value};

use crate::answer::OurSide;
use crate::http::{self, Http, NoReply};
use crate::models::{Billing, JEV_1_13};
use crate::money::{micro, Bill};
use crate::vendor::{Decider, Ending, JevCall, JevReply, RawPick, RequestFailed};

const URL: &str = "https://api.typesafe.ai/v1/systemone";

/// The one question's name in the request and the reply.
pub(crate) const QUESTION: &str = "q0";

/// Every Jev call carries a fixed envelope of about 310 input tokens, and state text adds about 1 token per 5
/// characters (J6, 2026-10-06; English only). The rev 15 seed of 50 was wrong.
pub(crate) const ENVELOPE_TOKENS: u64 = 310;

/// Over this many bytes of state plus question, Jev is not asked: bytes are a proof (a token is never less than one
/// byte), over-refusing about 5x on English. J5 found the vendor's own too-long reply but not where its limit sits,
/// so these two numbers stand until the docs or a bracket probe state it.
pub(crate) const MAX_STATE_BYTES: usize = 32_000;
pub(crate) const MAX_BODY_BYTES: usize = 64_000;

const TOO_LONG: &str = "max_tokens_exceeded";

/// The `error_type` strings of a 429 that means the account is out of quota or credit, and of one that is only a
/// rate limit. J4 saw no 429 at all (120 concurrent calls all answered 200), so both sets are still empty and every
/// 429 is "throttle unrecognised": loud for a measured check, never a paid fall-through. A real rate-limit 429 falls
/// to the fallback only once J4 has named its type.
const QUOTA_TYPES: &[&str] = &[]; // standard: TypeSafe API reference (docs.typesafe.ai/api.md), the `error_type` values; none observed yet (J4)
const RATE_LIMIT_TYPES: &[&str] = &[]; // standard: TypeSafe API reference (docs.typesafe.ai/api.md), the `error_type` values; none observed yet (J4)

/// What this vendor's failed request came to. Module-private vocabulary: the other vendors have their own, so none
/// of them carries a case it can never receive. Raw numbers and short type tokens only, never a vendor's sentence.
#[derive(Debug)]
pub(crate) enum Fault {
    NoReply(NoReply),
    /// A 2xx whose body is not JSON.
    Garbled,
    Status { code: u16, error_type: Option<String> },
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

pub(crate) struct TypeSafe {
    setup: Result<Transport, OurSide>,
}

impl TypeSafe {
    /// `None` is a process that never asks Jev: a check that needs him ends `OnOurSide`, free, and one still measuring is answered by its fallback.
    pub(crate) fn new(key: Option<&str>, http: Http) -> TypeSafe {
        let setup = match (http, key.map(http::bearer)) {
            (Http::Ready(client), Some(Some(auth))) => Ok(Transport { client, auth }),
            (Http::Ready(_), Some(None)) => Err(OurSide::KEY_REFUSED),
            (Http::Ready(_), None) => Err(OurSide::NO_DECIDER_KEY),
            (Http::Broken, _) => Err(OurSide::NO_HTTP_CLIENT),
        };
        TypeSafe { setup }
    }
}

#[async_trait]
impl Decider for TypeSafe {
    fn ready(&self) -> Result<(), OurSide> {
        match &self.setup {
            Ok(_) => Ok(()),
            Err(why) => Err(*why),
        }
    }

    fn encode(&self, call: &JevCall) -> Result<Vec<u8>, OurSide> {
        encode(call)
    }

    async fn send(&self, _check: &'static str, body: Vec<u8>) -> Result<JevReply, RequestFailed> {
        self.exchange(body).await.map_err(failed)
    }
}

impl TypeSafe {
    async fn exchange(&self, body: Vec<u8>) -> Result<JevReply, Fault> {
        let transport = match &self.setup {
            Ok(t) => t,
            Err(why) => return Err(Fault::NotSent(*why)),
        };
        let (code, bytes) = http::post(&transport.client, URL, &transport.auth, body).await?;
        if (200..300).contains(&code) {
            read_reply(&bytes)
        } else {
            Err(read_failure(code, &bytes))
        }
    }
}

/// Free functions so the scripted vendor under `fakes` runs the SAME encoding and the SAME sorting of endings as
/// the real one: only the network is replaced.
pub(crate) fn encode(call: &JevCall) -> Result<Vec<u8>, OurSide> {
    // Ascending by key, the only order ever measured; `JevCall.options` is already sorted.
    let mut criteria = Map::new();
    for option in &call.options {
        criteria.insert(option.key().to_owned(), json!(option.criterion()));
    }
    let question = json!({ "type": "choice", "instructions": call.instructions, "criteria": Value::Object(criteria) });
    let mut body = Map::new();
    body.insert("state".to_owned(), call.state.clone());
    body.insert("model".to_owned(), json!(JEV_1_13.slug()));
    body.insert("questions".to_owned(), json!({ QUESTION: question }));
    match serde_json::to_vec(&Value::Object(body)) {
        Ok(bytes) => Ok(bytes),
        Err(_) => Err(OurSide::REQUEST_UNWRITABLE),
    }
}

/// The scripted vendor calls this too, so a scripted fault is sorted exactly as a real one. The TypeSafe docs are
/// silent on whether a failed request is billed, so the hold stays counted until J2 quotes a sentence (design 6.2).
pub(crate) fn failed(fault: Fault) -> RequestFailed {
    RequestFailed { ending: classify(&fault), cost: FailCost::unknown() }
}

fn classify(fault: &Fault) -> Ending {
    match fault {
        Fault::NoReply(NoReply::Hung | NoReply::Dropped) => Ending::World,
        // A 200 that is not JSON: a garbled reply is the world's, and the fallback answers.
        Fault::Garbled => Ending::World,
        Fault::NotSent(why) => Ending::Ours { why: *why, shut: false },
        Fault::Status { code, error_type } => {
            let kind = error_type.as_deref();
            match *code {
                408 | 500..=599 => Ending::World,
                401 | 403 => Ending::Ours { why: OurSide::KEY_REFUSED, shut: true },
                404 => Ending::Ours { why: OurSide::MODEL_GONE, shut: true },
                400 if kind == Some(TOO_LONG) => Ending::TooBig, // standard: TypeSafe API reference (docs.typesafe.ai/api.md), `error_type`; observed in J5
                // HTTP 413 Payload Too Large is a per-input size rejection, not a check-wide refusal:
                // treating it as `TooBig` lets the fallback answer without latching Jev off for smaller inputs.
                413 => Ending::TooBig,
                // One broken check must not shut the working ones, so a rejected question shuts no window.
                400 | 422 => Ending::Ours { why: OurSide::QUESTION_REJECTED, shut: false },
                429 => match kind {
                    Some(k) if QUOTA_TYPES.contains(&k) => Ending::Ours { why: OurSide::ACCOUNT_OUT, shut: true },
                    Some(k) if RATE_LIMIT_TYPES.contains(&k) => Ending::World,
                    // Shut the window so callers stop paying Jev + fallback during a throttle storm,
                    // while still retrying Jev once SHUT_FOR elapses instead of permanently latching.
                    _ => Ending::Ours { why: OurSide::THROTTLE_UNRECOGNISED, shut: true },
                },
                _ => Ending::Ours { why: OurSide::UNRECOGNISED_STATUS, shut: false },
            }
        }
    }
}

/// The reply in our types. A 200 that holds no readable answer to our question is still a reply: its usage is
/// stated, and the pick is `None` so the fallback answers.
fn read_reply(bytes: &[u8]) -> Result<JevReply, Fault> {
    let Ok(Value::Object(root)) = serde_json::from_slice::<Value>(bytes) else {
        return Err(Fault::Garbled);
    };
    let served_as = root.get("model").and_then(Value::as_str).map(str::to_owned);
    let pick = root.get("answers").and_then(|a| a.get(QUESTION)).and_then(read_pick);
    Ok(JevReply { served_as, pick, cost: listed_cost(root.get("usage")) })
}

fn read_pick(answer: &Value) -> Option<RawPick> {
    let choice = answer.get("choice").and_then(Value::as_str)?.to_owned();
    let probabilities = match answer.get("probabilities").and_then(Value::as_object) {
        Some(map) => map.iter().filter_map(|(k, v)| v.as_f64().map(|p| (k.clone(), p))).collect(),
        None => Vec::new(),
    };
    let confidence = answer.get("confidence").and_then(Value::as_f64);
    Some(RawPick { choice, probabilities, confidence })
}

/// Jev states no dollar figure, only usage, so the bill is our rate table times its input tokens
/// (booked as `Bill::listed` so `budget` marks `listed = true`). Missing or zero usage is `unknown`, never zero.
fn listed_cost(usage: Option<&Value>) -> Bill {
    let Billing::Metered(rates) = JEV_1_13.billing() else {
        return Bill::unknown();
    };
    let tokens = usage.and_then(|u| u.get("input_tokens")).and_then(Value::as_u64);
    match tokens.map(|t| micro(t, rates.in_per_mtok())) {
        Some(Ok(usd)) => Bill::listed(usd),
        _ => Bill::unknown(),
    }
}

/// Two error body shapes: `{"detail": {"error_type": .., "message": ..}}` for most errors and
/// `{"detail": "<plain string>"}` for a malformed question (J4). A plain string has no type, so it is sorted by
/// status alone; every message is vendor text and is dropped.
fn read_failure(code: u16, bytes: &[u8]) -> Fault {
    let error_type = match serde_json::from_slice::<Value>(bytes) {
        Ok(body) => body
            .get("detail")
            .and_then(|d| d.get("error_type"))
            .and_then(Value::as_str)
            .map(str::to_owned),
        Err(_) => None,
    };
    Fault::Status { code, error_type }
}

#[cfg(test)]
mod tests {
    use super::*;
    use budget::{CallCost, Price, Usd};
    use serde_json::json;

    #[test]
    fn jev_rate_table_cost_is_booked_as_listed_not_provider_stated() {
        let usage = json!({ "input_tokens": 1_000_000 });
        let bill = listed_cost(Some(&usage));
        let Ok(expected_usd) = Usd::from_micro_usd(42_000) else { panic!("valid usd") };
        let Ok(expected_price) = Price::new(expected_usd) else { panic!("valid price") };
        assert_eq!(bill.call(), CallCost::at_price(expected_price));
        assert_ne!(bill.call(), CallCost::stated(expected_usd));
        assert_eq!(listed_cost(None).call(), CallCost::unknown());
    }
}
