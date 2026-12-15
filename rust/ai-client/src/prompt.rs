use std::marker::PhantomData;
use std::num::NonZeroUsize;
use std::time::Duration;

use schemars::JsonSchema;
use serde::Serialize;

use crate::answer::Reason;
use crate::digest::Digester;
use crate::json;
use crate::layout::{self, PROMPT_LAYOUT_VERSION};
use crate::models::{Context, GiveUp, Maker, Model};
use crate::schema;
use crate::seal;
use budget::Usd;

/// What a prompt can be asked about: any `Serialize + JsonSchema + Sync` type, or a [`Picture`](crate::Picture), which is a page a model that can see a file reads.
/// Sealed: nothing else is an input, so a prompt over a page is refused where it is written when a model on its list is blind, and there is one asking
/// for both ("the page is a field of the one request", not a second verb).
///
/// `Sync` because a `Call` holds `&I` while it runs on another thread, and `&I` is only safe to share if `I` is.
pub trait Asked: seal::Asked + Sync {
    /// Read by `Prompt::new`, which refuses a model that cannot see a file when the input is a page.
    #[doc(hidden)]
    const NEEDS_SIGHT: bool;
    /// True for [`Cached`](crate::Cached), whose shared prefix carries `cache_control: ephemeral`
    /// and can incur a 1.25x vendor cache-write surcharge on the first request.
    #[doc(hidden)]
    const HAS_CACHED_PREFIX: bool = false;
    /// The type whose schema the prompt's digest hashes for the input: the input's own, and `()` for a page, which is what a page-reading prompt has always hashed.
    #[doc(hidden)]
    type Described: JsonSchema;
}

impl<T: Serialize + JsonSchema + Sync> Asked for T {
    const NEEDS_SIGHT: bool = false;
    type Described = T;
}

/// A const in the owning crate: no registry, no file, no boot step. The owner of the text owns the models and
/// their order, one line beside the text.
pub struct Prompt<I, O> {
    name: &'static str,
    instructions: &'static str,
    models: &'static [Model],
    max_tokens: u32,
    /// A bound stated by the prompt, for every ask it makes. `None`: each model's own bound (the usual case).
    give_up: Option<GiveUp>,
    request_byte_limit: Option<NonZeroUsize>,
    // `fn(&I) -> O` so a prompt is Send and Sync whatever its types are: it holds no value of either.
    types: PhantomData<fn(&I) -> O>,
}

impl<I: Asked, O> Prompt<I, O> {
    /// One or more models, tried in order, and the cap. An empty list, or a transcriber in it, is a compile error in
    /// a const; so is a model that cannot see a file when the input is a `Picture`. `max_tokens` counts reasoning tokens: it is the number
    /// sent AND the number the hold is priced on.
    pub const fn new(name: &'static str, instructions: &'static str, models: &'static [Model], max_tokens: u32) -> Self {
        assert!(!models.is_empty(), "a prompt needs at least one model");
        let mut rest = models;
        while let [model, tail @ ..] = rest {
            assert!(!matches!(model.context(), Context::Audio { .. }), "a transcriber cannot write a prompt's answer");
            assert!(!I::NEEDS_SIGHT || matches!(model.sight(), crate::models::Sight::Pictures), "a model that cannot see a file cannot read a page");
            rest = tail;
        }
        Prompt { name, instructions, models, max_tokens, give_up: None, request_byte_limit: None, types: PhantomData }
    }

    /// Maximum native reservations for one call: first and possible repair for every listed model, rounded per request.
    /// Requires an explicit request-byte limit. Includes framing and, for a Picture, the native declared page-token allowance.
    /// This bounds reservations, not a vendor's eventual bill or an entire multi-request chat and its tools.
    pub fn maximum_reservation(&self) -> Result<Usd, QuoteRefused> {
        let limit = self.request_byte_limit.ok_or(QuoteRefused::Unbounded)?;
        let raw_input = u64::try_from(limit.get()).map_err(|_overflow| QuoteRefused::Overflow)?;
        // A cached prefix can bill 1.25x on its first (cache-write) request.
        let input = if I::HAS_CACHED_PREFIX {
            raw_input.checked_mul(5).ok_or(QuoteRefused::Overflow)?.div_ceil(4)
        } else {
            raw_input
        };
        let input = input.checked_add(if I::NEEDS_SIGHT { crate::money::PICTURE_HOLD_TOKENS } else { 0 }).ok_or(QuoteRefused::Overflow)?;
        let mut total = Usd::ZERO;
        for model in self.models {
            let rates = model.rates().ok_or(QuoteRefused::Unpriced { model: *model })?;
            let held = crate::money::reservation_for(rates, input, u64::from(self.max_tokens)).map_err(|_overflow| QuoteRefused::Overflow)?;
            total = total.checked_add(held).and_then(|sum| sum.checked_add(held)).ok_or(QuoteRefused::Overflow)?;
        }
        Ok(total)
    }
}

impl<I, O> Prompt<I, O> {
    /// Limits the complete encoded request, including schema, framing and repair text, before any hold or send.
    /// An oversized request ends with `Reason::InputTooBig`, retaining earlier receipts; nothing is truncated.
    /// Like other execution bounds this does not change the wording digest. With chat, both limits apply.
    pub const fn with_request_byte_limit(self, bytes: NonZeroUsize) -> Self {
        Prompt { request_byte_limit: Some(bytes), ..self }
    }

    /// Internal upper bound on additional encoded bytes a repair ask may add on top of its
    /// model's first ask (undecodable assistant reply + repair framing + error text), keeping
    /// `reservation_for` a sound upper bound without leaking repair-framing details to callers.
    pub(crate) const fn repair_headroom(&self) -> usize {
        (self.max_tokens as usize).saturating_mul(8).saturating_add(2_048)
    }

    pub(crate) fn request_byte_limit(&self) -> Option<NonZeroUsize> {
        self.request_byte_limit
    }

    /// A longer (or shorter) time limit for THIS prompt's asks, in place of each model's own, which was measured on short prompts. A model's
    /// give-up is the slowest call seen on the short inputs it was timed on; a prompt that sends tens of thousands of tokens sits in the
    /// tail of that and is cut off after it has been paid for (a cut call is settled Unknown, and the caller gets nothing). `GiveUp` says
    /// what was observed at this prompt's size, as `models.rs` does for a model: `measured` with its record, or `unmeasured` with the limit the number
    /// was derived from. It applies to every model on the list and to the repair ask, so state it only for a list the measurement covers.
    /// `longest_call` follows it. It is not part of the digest (a bound is not what a prompt IS, as a model is not).
    pub const fn give_up_after(self, bound: GiveUp) -> Self {
        Prompt { give_up: Some(bound), ..self }
    }

    /// Is every model this prompt may ask made by someone other than `worker`'s makers? A reader that shares its maker with the work it judges
    /// shares its habits of error and tends to like its own kind of answer, so independence is a check at construction and not a comment beside
    /// a constant. `worker` is what the caller states about the work being judged: `LUNA.maker()` for a worker that runs Luna. The first model on
    /// the list that shares a maker is the one reported.
    pub fn independent_of(&self, worker: &[Maker]) -> Result<(), SameMaker> {
        match self.models.iter().find(|model| worker.contains(&model.maker())) {
            Some(model) => Err(SameMaker { reader: *model }),
            None => Ok(()),
        }
    }

    /// The bound an ask of `model` under this prompt runs with.
    pub(crate) fn give_up_for(&self, model: &Model) -> GiveUp {
        self.give_up.unwrap_or_else(|| model.give_up())
    }

    pub(crate) fn name(&self) -> &'static str {
        self.name
    }

    pub(crate) fn instructions(&self) -> &'static str {
        self.instructions
    }

    pub(crate) fn models(&self) -> &'static [Model] {
        self.models
    }

    pub(crate) fn max_tokens(&self) -> u32 {
        self.max_tokens
    }

    /// The most bytes of the user block `json` sends before it refuses with `Reason::InputTooBig`, free and before any hold.
    /// It is a POLICY CEILING, not a measurement of any model: it takes the smallest window on the list, in tokens, and uses
    /// that number as a count of bytes. Bytes and tokens are different units and ai-client has no tokenizer, so an input over
    /// this proves nothing about tokens (text runs several bytes to a token, so a window of this many tokens holds more bytes
    /// than this) and the refusal can turn away an input a model would take. The ceiling is safe in one direction only: a token
    /// covers at least one byte, so a user block at or under it has no more tokens than the smallest window has. It does not
    /// count the instructions or the room for the reply, so an input under it can still be too big for a model, which the
    /// vendor then refuses after a paid ask. `[MERCURY_2_5, LUNA]` is Mercury's 260,000. A list that states no window refuses
    /// nothing for size and gives `usize::MAX`; no list a caller can write is like that, since every public model but a
    /// transcriber (which `new` refuses) states one.
    ///
    /// Private: a caller asks `room_left`, which counts the frame ai-client lays the input in, so the caller keeps no copy of that layout.
    pub(crate) fn largest_input(&self) -> usize {
        let smallest_window = self
            .models
            .iter()
            .filter_map(|m| match m.context() {
                Context::Tokens(n) => Some(n),
                Context::Audio { .. } | Context::NotApplicable => None,
            })
            .fold(u64::MAX, u64::min);
        usize::try_from(smallest_window).unwrap_or(usize::MAX)
    }

    /// Twice the sum of this prompt's give-ups (its own, if it states one, else each model's), because each model can be asked twice (its first ask, then a
    /// repair after a reply that would not decode, and the repair only follows a reply that came): `[MERCURY_2_5,
    /// LUNA]` is 2 x (10 s + 14 s) = 48 s. One ask; memo's `Limits.max_run` must cover the SUM over every ask one
    /// job makes.
    pub fn longest_call(&self) -> Duration {
        self.models.iter().map(|m| self.give_up_for(m).duration()).sum::<Duration>() * 2
    }
}

/// Why a prompt's maximum reservations cannot be quoted. Never replaced by a zero estimate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QuoteRefused {
    /// No encoded-request ceiling was stated.
    Unbounded,
    /// The configured model has no token price.
    Unpriced { model: Model },
    /// The complete maximum cannot be represented as money.
    Overflow,
    /// The request could not be serialized or encoded.
    CannotEncode,
    /// The input exceeds the prompt's input ceiling or `request_byte_limit`.
    InputTooBig,
}

impl std::fmt::Display for QuoteRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unbounded => f.write_str("no reservation bound is available for this request"),
            Self::Unpriced { model } => write!(f, "{model} has no token price"),
            Self::Overflow => f.write_str("the prompt reservation exceeds money representation"),
            Self::CannotEncode => f.write_str("the request could not be encoded"),
            Self::InputTooBig => f.write_str("the input exceeds the prompt's size limit"),
        }
    }
}

impl<I: Serialize + JsonSchema, O: JsonSchema> Prompt<I, O> {
    /// How many bytes of room are left once `input` is laid out as it is sent: 0 when it is at the ceiling or over it (or cannot be written as JSON).
    /// It counts the frame ai-client puts round each field (the `<field>` blocks, a string shown as its text), which is what a caller that wants to
    /// fill the window needs and used to keep a copy of. With no request-byte limit this is the room under the input ceiling, a policy ceiling and
    /// not a proof about tokens (`largest_input`): an input with room left is not refused for size.
    ///
    /// With a request-byte limit it is also the room under that limit, and the answer is the smaller of the two. That side is measured, never
    /// estimated: the first request `json` sends for this input (the instructions, the answer's schema, the provider settings, the input with its
    /// tags stood in and its text escaped) is built by the code that sends it and written by the sender's encoder, once for every model on the
    /// list, and the biggest one counts. Free: no client, no hold, nothing sent. More than 0 means no listed model's first ask is refused for
    /// size. 0 promises nothing, and an input that is over the limit with nothing in it gets 0 like any other. A byte of room is a byte of the
    /// request, and one character of input can take several of them, so ask again about the input that will be sent and do not subtract.
    ///
    /// The repair ask is not covered. It holds the model's own reply, which does not exist until a model has written it, so nothing here stands
    /// in for its size: it is measured when it is sent, and one over the limit ends `Reason::InputTooBig` after the first ask was paid for.
    /// Money is not read here; it is checked when each request is sent.
    ///
    /// `O: JsonSchema` because the answer's schema is part of the request. Every prompt that can be asked already has it.
    pub fn room_left(&self, input: &I) -> usize {
        let Ok(value) = serde_json::to_value(input) else { return 0 };
        let user = layout::user(&value);
        let room = self.largest_input().saturating_sub(user.len());
        let Some(limit) = self.request_byte_limit else { return room };
        if room == 0 {
            return 0;
        }
        match json::largest_first_request(self, user) {
            Ok(request) => room.min(limit.get().saturating_sub(request)),
            Err(_encoding_error) => 0,
        }
    }
}

impl<I: Asked, O: JsonSchema> Prompt<I, O> {
    /// Upper bound on native Budget reservations for one `AiClient::json` call with `input`:
    /// exact encoded first ask plus the bounded repair ask (`first_bytes + repair_headroom()`,
    /// clamped by `request_byte_limit` and each model's context window), rounded per ask and
    /// summed across every listed model. Includes the native declared page-token allowance for
    /// a `Picture` input. Works with or without `request_byte_limit`.
    ///
    /// Returns `Err(QuoteRefused::InputTooBig)` if the laid-out input exceeds `largest_input()`
    /// or any listed model's encoded first ask exceeds `request_byte_limit`.
    pub fn reservation_for(&self, input: &I) -> Result<Usd, QuoteRefused> {
        let laid = input.lay_out().map_err(|reason| match reason {
            Reason::InputTooBig => QuoteRefused::InputTooBig,
            _ => QuoteRefused::CannotEncode,
        })?;
        let laid_bytes = laid
            .cached_prefix
            .as_deref()
            .map_or(0, str::len)
            .saturating_add(laid.user.len());
        if laid_bytes > self.largest_input() {
            return Err(QuoteRefused::InputTooBig);
        }
        let per_model = json::first_requests_for_laid(self, &laid)
            .map_err(|_encode_err| QuoteRefused::CannotEncode)?;
        let pic_data_len = laid.picture.as_ref().map_or(0, |p| crate::money::bytes(p.data_url_len()));
        let page_tokens = if laid.picture.is_some() { crate::money::PICTURE_HOLD_TOKENS } else { 0 };
        let has_cache_prefix = laid.cached_prefix.is_some();
        let headroom = self.repair_headroom();

        let mut total = Usd::ZERO;
        for (model, first_len) in per_model {
            if self.request_byte_limit.is_some_and(|limit| first_len > limit.get()) {
                return Err(QuoteRefused::InputTooBig);
            }
            let rates = model.rates().ok_or(QuoteRefused::Unpriced { model })?;
            let mut repair_len = first_len.saturating_add(headroom);
            if let Some(limit) = self.request_byte_limit {
                repair_len = repair_len.min(limit.get());
            }
            if let Context::Tokens(window) = model.context() {
                repair_len = repair_len.min(usize::try_from(window).unwrap_or(usize::MAX));
            }
            let scale_cache = |raw: u64| -> Result<u64, QuoteRefused> {
                if has_cache_prefix {
                    raw.checked_mul(5).ok_or(QuoteRefused::Overflow).map(|n| n.div_ceil(4))
                } else {
                    Ok(raw)
                }
            };
            let first_in = scale_cache(crate::money::bytes(first_len).saturating_sub(pic_data_len))?
                .checked_add(page_tokens)
                .ok_or(QuoteRefused::Overflow)?;
            let repair_in = scale_cache(crate::money::bytes(repair_len).saturating_sub(pic_data_len))?
                .checked_add(page_tokens)
                .ok_or(QuoteRefused::Overflow)?;
            let first_hold = crate::money::reservation_for(rates, first_in, u64::from(self.max_tokens))
                .map_err(|_overflow| QuoteRefused::Overflow)?;
            let repair_hold = crate::money::reservation_for(rates, repair_in, u64::from(self.max_tokens))
                .map_err(|_overflow| QuoteRefused::Overflow)?;
            total = total
                .checked_add(first_hold)
                .and_then(|sum| sum.checked_add(repair_hold))
                .ok_or(QuoteRefused::Overflow)?;
        }
        Ok(total)
    }

    /// `"<name>:<64 hex>"` of: name; the system text AS SENT (the owner's instructions plus what ai-client adds to
    /// them); schema of `I`; schema of `O` AS SENT; the layout version of the user block. NOT the models, their
    /// order, the cap or the rates, so a model switch moves no digest. This is memo's `prompt_digest`.
    pub fn digest(&self) -> String {
        let mut d = Digester::new();
        d.text("name", self.name);
        // The text actually sent, so an edit to ai-client's own added words moves every digest by itself.
        d.text("instructions", &layout::system(self.instructions));
        d.text("input", &schema::of_input::<I::Described>().to_string());
        d.text("output", &schema::sent::<O>().to_string());
        d.text("layout", &PROMPT_LAYOUT_VERSION.to_string());
        d.finish(self.name)
    }
}

/// A reader and the work it judges share a maker. NOT `std::error::Error`, like the rest of this crate's endings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SameMaker {
    /// The model on the prompt's list that shares a maker with the worker; `reader.maker()` is the shared one.
    pub reader: Model,
}

impl std::fmt::Display for SameMaker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "the reader ({}) and the worker are both made by {}", self.reader, self.reader.maker())
    }
}

#[cfg(test)]
mod reservation_tests {
    use super::*;
    use crate::models::{FIXED_ANSWER, LUNA, SONNET_5_5};

    #[test]
    fn quotation_refuses_missing_rates_and_overflow_and_follows_output_caps() {
        let one = NonZeroUsize::MIN;
        let unpriced: Prompt<(), ()> = Prompt::new("unpriced", "Read.", &[FIXED_ANSWER], 1).with_request_byte_limit(one);
        assert_eq!(unpriced.maximum_reservation(), Err(QuoteRefused::Unpriced { model: FIXED_ANSWER }));
        let huge: Prompt<(), ()> = Prompt::new("overflow", "Read.", &[SONNET_5_5], u32::MAX).with_request_byte_limit(NonZeroUsize::MAX);
        assert_eq!(huge.maximum_reservation(), Err(QuoteRefused::Overflow));
        let small: Prompt<(), ()> = Prompt::new("rounded", "Read.", &[LUNA], 1).with_request_byte_limit(one);
        let bigger: Prompt<(), ()> = Prompt::new("rounded", "Read.", &[LUNA], 100).with_request_byte_limit(one);
        // Both input and output round up to one micro-dollar, separately for first and repair.
        assert_eq!(small.maximum_reservation().map(|usd| usd.micro_usd()), Ok(4));
        assert!(bigger.maximum_reservation().is_ok_and(|usd| small.maximum_reservation().is_ok_and(|lower| usd > lower)));
    }
}
