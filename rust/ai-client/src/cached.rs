//! A prompt input split into a shared `prefix` (cached across calls by the vendor) and a per-call
//! `input`: the input type of a `Prompt<Cached<P, I>, O>`.
//!
//! Callers that run many questions over one large shared context (for example, all place citations
//! sharing a neighborhood's extracted quotations) put the shared context in `P` and the per-call
//! question in `I`. Both halves use the exact same `<field>` framing as ordinary inputs; on the
//! wire, `prefix` rides first with `cache_control: {"type": "ephemeral"}` so repeat calls read the
//! cached prefix at the vendor's cached-input rate (measured 2026-12-15 on OpenRouter: 10-11x
//! cheaper on both `anthropic/claude-haiku-5.5` and `openai/gpt-6-luna`, and gracefully ignored on
//! prefixes below the vendor's minimum cache size).

use std::sync::Arc;

use schemars::JsonSchema;
use serde::Serialize;
use serde_json::{json, Value};

use crate::answer::{OurSide, Reason};
use crate::layout;
use crate::prompt::Asked;
use crate::seal::{self, Laid};

/// Pairs a shared `prefix` (marked for vendor prompt caching) with a per-call `input`.
/// Does not implement `Serialize`, so it never collides with the blanket `Asked` impl and cannot
/// be accidentally flattened into a single uncached block.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cached<P, I> {
    prefix: P,
    input: I,
}

impl<P, I> Cached<P, I> {
    /// Pair a shared cacheable `prefix` with the per-call `input`.
    pub fn new(prefix: P, input: I) -> Self {
        Self { prefix, input }
    }

    pub fn prefix(&self) -> &P {
        &self.prefix
    }

    pub fn input(&self) -> &I {
        &self.input
    }
}

impl<P, I> seal::Asked for Cached<P, I>
where
    P: Serialize + JsonSchema + Sync,
    I: Serialize + JsonSchema + Sync,
{
    fn lay_out(&self) -> Result<Laid, Reason> {
        let Ok(prefix_val) = serde_json::to_value(&self.prefix) else {
            return Err(Reason::OnOurSide(OurSide::INPUT_CANNOT_BE_WRITTEN));
        };
        let Ok(input_val) = serde_json::to_value(&self.input) else {
            return Err(Reason::OnOurSide(OurSide::INPUT_CANNOT_BE_WRITTEN));
        };
        let cached_prefix = layout::user(&prefix_val);
        let user = layout::user(&input_val);
        // Scripted fake vendors inspect `Laid::value` by field name; merge object halves so
        // splitting an existing struct into `Cached<P, I>` preserves every field lookup.
        let value = match (prefix_val, input_val) {
            (Value::Object(mut merged), Value::Object(rest)) => {
                for (k, v) in rest {
                    merged.insert(k, v);
                }
                Value::Object(merged)
            }
            (p, i) => json!({ "prefix": p, "input": i }),
        };
        Ok(Laid {
            cached_prefix: Some(cached_prefix),
            user,
            picture: None,
            value: Some(Arc::new(value)),
        })
    }
}

impl<P, I> Asked for Cached<P, I>
where
    P: Serialize + JsonSchema + Sync,
    I: Serialize + JsonSchema + Sync,
{
    const NEEDS_SIGHT: bool = false;
    const HAS_CACHED_PREFIX: bool = true;
    type Described = (P, I);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{HAIKU_5_5, LUNA};
    use crate::openrouter::encode;
    use crate::prompt::Prompt;
    use crate::vendor::{Repair, WriteCall};
    use serde::Deserialize;
    use std::num::NonZeroUsize;

    #[derive(Serialize, JsonSchema)]
    struct SharedQuotes {
        quotes: Vec<String>,
    }

    #[derive(Serialize, JsonSchema)]
    struct PlaceAsk {
        name: String,
        sentence: String,
    }

    #[derive(Deserialize, JsonSchema)]
    struct Reply {
        #[allow(dead_code)]
        ok: bool,
    }

    const CACHED_ASK: Prompt<Cached<SharedQuotes, PlaceAsk>, Reply> =
        Prompt::new("cached-place-ask", "Pick a candidate.", &[HAIKU_5_5, LUNA], 64);

    fn encode_call(cached_prefix: Option<String>, repair: Option<Repair>) -> Value {
        let call = WriteCall {
            model: HAIKU_5_5,
            system: layout::system("Pick."),
            turns: Arc::from([crate::chat::Turn::User {
                text: "<name>\nCorcoran\n</name>".to_owned(),
            }]),
            max_tokens: 64,
            schema_name: "cached-place-ask",
            schema: Arc::new(json!({ "type": "object" })),
            picture: None,
            cached_prefix,
            repair,
            tools: None,
            input: None,
        };
        let Ok(bytes) = encode(&call) else { panic!("request encodes") };
        let Ok(value) = serde_json::from_slice(&bytes) else { panic!("valid JSON") };
        value
    }

    #[test]
    fn cached_prefix_rides_as_ephemeral_block_zero_with_varying_input_in_block_one() {
        let input = Cached::new(
            SharedQuotes { quotes: vec!["City of Corcoran, MN.".to_owned()] },
            PlaceAsk { name: "Corcoran".to_owned(), sentence: "Met in Corcoran.".to_owned() },
        );
        let Ok(laid) = seal::Asked::lay_out(&input) else { panic!("lays out") };
        let Some(prefix) = laid.cached_prefix.clone() else { panic!("has cached prefix") };
        assert!(prefix.contains("<quotes>"), "{prefix}");
        assert!(laid.user.contains("<name>\nCorcoran\n</name>"), "{}", laid.user);
        // Merged value preserves top-level fields for scripted fake vendors.
        let Some(val) = laid.value.as_ref() else { panic!("has value") };
        assert_eq!(val.pointer("/name"), Some(&json!("Corcoran")));
        assert_eq!(val.pointer("/quotes/0"), Some(&json!("City of Corcoran, MN.")));

        let sent = encode_call(Some(prefix.clone()), None);
        assert_eq!(sent.pointer("/messages/1/content/0/type"), Some(&json!("text")));
        assert_eq!(sent.pointer("/messages/1/content/0/text"), Some(&json!(prefix)));
        assert_eq!(
            sent.pointer("/messages/1/content/0/cache_control"),
            Some(&json!({ "type": "ephemeral" }))
        );
        assert_eq!(sent.pointer("/messages/1/content/1/type"), Some(&json!("text")));
        assert_eq!(
            sent.pointer("/messages/1/content/1/text"),
            Some(&json!("<name>\nCorcoran\n</name>"))
        );
    }

    #[test]
    fn repair_turn_preserves_cached_prefix_on_turn_zero() {
        let sent = encode_call(
            Some("<quotes>\n[\"q1\"]\n</quotes>".to_owned()),
            Some(Repair {
                reply: "bad".to_owned(),
                error: "expected json".to_owned(),
                max_body_bytes: None,
            }),
        );
        assert_eq!(
            sent.pointer("/messages/1/content/0/cache_control"),
            Some(&json!({ "type": "ephemeral" }))
        );
        assert_eq!(sent.pointer("/messages/2/role"), Some(&json!("assistant")));
        assert_eq!(sent.pointer("/messages/3/role"), Some(&json!("user")));
    }

    #[test]
    fn maximum_reservation_includes_cache_write_headroom() {
        #[derive(Serialize, JsonSchema)]
        struct Plain {
            quotes: Vec<String>,
            name: String,
            sentence: String,
        }
        const PLAIN_ASK: Prompt<Plain, Reply> =
            Prompt::new("cached-place-ask", "Pick a candidate.", &[HAIKU_5_5, LUNA], 64);

        let Some(limit) = NonZeroUsize::new(40_000) else { panic!("non-zero") };
        let Ok(plain_res) = PLAIN_ASK.with_request_byte_limit(limit).maximum_reservation() else {
            panic!("plain quote");
        };
        let Ok(cached_res) = CACHED_ASK.with_request_byte_limit(limit).maximum_reservation() else {
            panic!("cached quote");
        };
        assert!(
            cached_res.micro_usd() > plain_res.micro_usd(),
            "cached reservation ({cached_res}) must exceed plain ({plain_res}) for 1.25x cache write headroom"
        );
    }
}
