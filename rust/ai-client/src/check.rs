use std::marker::PhantomData;
use std::time::Duration;

use schemars::JsonSchema;
use serde::de::DeserializeOwned;
use serde::Serialize;

use budget::Usd;

use crate::digest::Digester;
use crate::models::{Billing, JEV_1_13};
use crate::prompt::{Prompt, QuoteRefused};
use crate::schema;
use crate::typesafe::ENVELOPE_TOKENS;

/// How the question is laid out for Jev. Moves every check's digest when it changes, so every record goes stale
/// until it is measured again.
pub(crate) const CHECK_LAYOUT_VERSION: u32 = 1;

/// The one backend a check can have, hashed into its digest so a second decider would be a different check.
const BACKEND: &str = "typesafe";

/// One option of a closed question: its key (the variant name in snake_case) and an optional description.
/// Public only so the derive can write its table; there is nothing for a caller to do with one.
#[doc(hidden)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChoiceOption {
    key: &'static str,
    description: Option<&'static str>,
}

impl ChoiceOption {
    pub const fn new(key: &'static str, description: Option<&'static str>) -> ChoiceOption {
        ChoiceOption { key, description }
    }

    pub(crate) fn key(&self) -> &'static str {
        self.key
    }

    pub(crate) fn description(&self) -> Option<&'static str> {
        self.description
    }

    /// What Jev is told each option means. An option with no description of its own is described by its key:
    /// the criteria map has no slot for "nothing", and an invented sentence would be a lie in the question.
    pub(crate) fn criterion(&self) -> &'static str {
        match self.description {
            Some(text) => text,
            None => self.key,
        }
    }
}

/// Sealed; only `#[derive(Choices)]` (a sibling crate, `ai-client/derive`) on a fieldless enum. The derive also
/// implements `Deserialize` and `JsonSchema` from the same keys, so Jev's option keys and the fallback's allowed
/// values are ONE list.
pub trait Choices: Copy + Send + Sync + 'static + DeserializeOwned + JsonSchema + crate::__ai_client::Sealed {
    #[doc(hidden)]
    const OPTIONS: &'static [ChoiceOption];

    #[doc(hidden)]
    fn key(self) -> &'static str;
}

/// Options are sent SORTED by key whatever the enum's declared order: sorted is the only order ever
/// measured (speed-branch evidence), and the digest hashes the order sent.
pub(crate) fn sorted_options<C: Choices>() -> Vec<ChoiceOption> {
    let mut options = C::OPTIONS.to_vec();
    options.sort_by_key(ChoiceOption::key);
    options
}

/// Fields private, so no public value carries a cut (ruling 3). Written by the scoring tool as a `pub const`.
pub struct Record {
    check: &'static str,
    cut_ppm: u32,
    evidence: &'static str,
}

impl Record {
    /// `check` is the check's `digest()`. `cut_ppm` is the highest probability, in parts per million, a wrong pick
    /// had for the option it picked in the evidence; a Jev pick is used only when its probability for that
    /// option is STRICTLY above it. `evidence` is a repo path to the samples and the human labels; ai-client
    /// never reads it. Nothing else is checked: a cut of 1,000,000 or more can never be exceeded and a wrong
    /// digest never equals `digest()`, so both fail closed to the fallback.
    pub const fn new(check: &'static str, cut_ppm: u32, evidence: &'static str) -> Record {
        Record { check, cut_ppm, evidence }
    }

    pub(crate) fn check(&self) -> &'static str {
        self.check
    }

    pub(crate) fn cut_ppm(&self) -> u32 {
        self.cut_ppm
    }

    pub(crate) fn evidence(&self) -> &'static str {
        self.evidence
    }
}

/// The one fallback a check names. It is the constructor, so a check with none or two cannot be written.
pub(crate) enum Fallback<I: 'static, C: 'static> {
    Prompt(&'static Prompt<I, C>),
    Answer(C),
}


/// A check's state is one slot; a check with neither call never asks Jev, so "an unmeasured check never lets a
/// pick through" holds with no guard.
#[derive(Clone, Copy)]
pub(crate) enum State {
    Unmeasured,
    Measuring { until: &'static str, max_calls: u32 },
    Measured(&'static Record),
    /// Jev is asked first; any valid pick is the final answer regardless of probability. The fallback is asked
    /// at most once only when Jev is unavailable. No measurement and no cut; if Jev refuses the check itself
    /// (`sent && !shut`, e.g. 400/422), the check enters a bounded half-open cooldown off Jev before probing again.
    JevFirst,
}

/// A const: name, instructions, the closed answer enum `C`, exactly one fallback (a prompt over the same input, or
/// a fixed answer), and an optional state. Choice questions only: a yes/no is a two-option Choice. A check names no
/// model: Jev is the only decider and its pin is hashed into the check's digest.
pub struct Check<I: 'static, C: 'static> {
    name: &'static str,
    instructions: &'static str,
    fallback: Fallback<I, C>,
    state: State,
    types: PhantomData<fn(&I)>,
}

impl<I: 'static, C: 'static> Check<I, C> {
    /// A fallback PROMPT: both answers matter, a paid model decides. It answers when Jev may not or cannot.
    pub const fn otherwise(name: &'static str, instructions: &'static str, fallback: &'static Prompt<I, C>) -> Self {
        Check { name, instructions, fallback: Fallback::Prompt(fallback), state: State::Unmeasured, types: PhantomData }
    }

    /// Jev asks first; any valid choice from Jev is the final answer. The fallback is asked at most once only when Jev is unavailable.
    pub const fn jev_first(name: &'static str, instructions: &'static str, fallback: &'static Prompt<I, C>) -> Self {
        Check { name, instructions, fallback: Fallback::Prompt(fallback), state: State::JevFirst, types: PhantomData }
    }

    /// A fixed FREE answer: Jev only skips, unsure means do the safe thing. No request, no row; `answered_by` is
    /// the private `"fixed-answer"` row.
    pub const fn otherwise_answer(name: &'static str, instructions: &'static str, answer: C) -> Self
    where
        C: Copy,
    {
        Check { name, instructions, fallback: Fallback::Answer(answer), state: State::Unmeasured, types: PhantomData }
    }

    /// No record yet. `until` is "YYYY-MM-DD", valid through the end of that UTC day; both bounds are required.
    /// The call count is kept per check in this process; a restart resets it, so the date is the outer bound.
    pub const fn measuring(mut self, until: &'static str, max_calls: u32) -> Self {
        self.state = State::Measuring { until, max_calls };
        self
    }

    /// The record the scoring tool wrote.
    pub const fn measured_in(mut self, record: &'static Record) -> Self {
        self.state = State::Measured(record);
        self
    }

    pub(crate) fn name(&self) -> &'static str {
        self.name
    }

    pub(crate) fn instructions(&self) -> &'static str {
        self.instructions
    }

    pub(crate) fn fallback(&self) -> &Fallback<I, C> {
        &self.fallback
    }

    pub(crate) fn state(&self) -> State {
        self.state
    }

    /// The longest one `decide` on this check can take: Jev's single ask, then the fallback prompt's whole
    /// `Prompt::longest_call()` (a fixed answer adds nothing). It counts Jev whatever the state, because a check
    /// that is unmeasured today is flipped to `.measuring` by one edit and memo's `Limits.max_run` is set once.
    /// This is the number a job that makes one `decide` must keep `max_run` at or above, summed over every ask the
    /// job makes, the same rule as `Prompt::longest_call()`.
    pub fn longest_call(&self) -> Duration {
        let jev = JEV_1_13.give_up().duration();
        match (&self.fallback, self.state) {
            // JevFirst: the fallback tries exactly one model once (no repair, no list walk).
            (Fallback::Prompt(prompt), State::JevFirst) => {
                let first = prompt.models().first().map_or(Duration::ZERO, |m| prompt.give_up_for(m).duration());
                jev + first
            }
            (Fallback::Prompt(prompt), _) => jev + prompt.longest_call(),
            (Fallback::Answer(_), _) => jev,
        }
    }
}

impl<I: JsonSchema + 'static, C: Choices> Check<I, C> {
    /// `"<name>:<64 hex>"` of: name; backend; instructions; every option's key and description IN THE ORDER SENT;
    /// the model pin; schema of `I`; the layout version. NOT the record, NOT the fallback (prompt or fixed answer):
    /// tuning a cut or editing the judge must not strand the other. The scoring tool prints it into the record's
    /// `check` field, and it is memo's `prompt_digest` for a decide row.
    pub fn digest(&self) -> String {
        let mut d = Digester::new();
        d.text("name", self.name);
        d.text("backend", BACKEND);
        d.text("instructions", self.instructions);
        for option in sorted_options::<C>() {
            d.text("option-key", option.key());
            match option.description() {
                Some(text) => d.text("option-description", text),
                None => d.text("option-has-no-description", ""),
            }
        }
        d.text("model", JEV_1_13.slug());
        d.text("input", &schema::of_input::<I>().to_string());
        d.text("layout", &CHECK_LAYOUT_VERSION.to_string());
        d.finish(self.name)
    }

    /// False only when the check's record names another wording: `digest()` moved after the scoring tool wrote the
    /// record, so no Jev pick passes and the fallback answers every call. A check with no record, or still
    /// measuring, has nothing to be stale and is current. `decide` asks this question itself on every call and logs a
    /// stale record once, so it is private: no caller asked it (every `is_current` in the tree is lantern's own `JudgeId` or supervisor's).
    pub(crate) fn is_current(&self) -> bool {
        match self.state {
            State::Measured(record) => record.check() == self.digest(),
            State::Unmeasured | State::Measuring { .. } | State::JevFirst => true,
        }
    }
}

impl<I: Serialize + JsonSchema + Sync + 'static, C: Choices> Check<I, C> {
    /// The key a `decide` row is stored under: the check's digest, then the fallback it answers with. A fallback PROMPT is its own digest; a fixed
    /// answer is the answer's key, so an edited answer moves the key, which a stored row must not survive (a different fixed answer is a different
    /// check). `digest()` alone is the record's: tuning a cut or editing the judge must not strand the other, but a stored answer depends on both.
    /// Callers used to stitch these two by hand, the same line in eleven places.
    pub fn digest_with_fallback(&self) -> String {
        match (&self.fallback, &self.state) {
            (Fallback::Prompt(prompt), State::JevFirst) => format!("{}|jev-first={}", self.digest(), prompt.digest()),
            (Fallback::Prompt(prompt), _) => format!("{}|{}", self.digest(), prompt.digest()),
            (Fallback::Answer(answer), _) => format!("{}|fixed-answer={}", self.digest(), answer.key()),
        }
    }

    /// Upper bound on what one `decide` on this check can cost when the state is `JevFirst`: Jev's
    /// request (sized on the actual encoded body) plus the fallback's first model (one attempt, no
    /// repair ask, as `SingleFallbackOf` sends it). Scope is `JevFirst` only; call this to size the
    /// wallet reservation before asking the model.
    ///
    /// Returns `Err(QuoteRefused::Unbounded)` for any state other than `JevFirst` and when the
    /// fallback is a fixed answer.
    pub fn reservation_for(&self, input: &I) -> Result<Usd, QuoteRefused> {
        if !matches!(self.state, State::JevFirst) {
            return Err(QuoteRefused::Unbounded);
        }
        let Fallback::Prompt(fallback) = &self.fallback else {
            return Err(QuoteRefused::Unbounded);
        };

        // Serialize input once; reuse for both Jev and fallback pricing.
        let state = serde_json::to_value(input).map_err(|_encode_err| QuoteRefused::CannotEncode)?;
        let user = crate::layout::user(&state);

        // Jev: encode the actual request body and size the hold at one token per byte (a token is
        // never less than one byte), plus the fixed envelope every Jev call carries.
        let options = sorted_options::<C>();
        let call = crate::vendor::JevCall { state, instructions: self.instructions(), options };
        let body = crate::typesafe::encode(&call).map_err(|_encode_err| QuoteRefused::CannotEncode)?;
        let Billing::Metered(jev_rates) = JEV_1_13.billing() else {
            return Err(QuoteRefused::Unpriced { model: JEV_1_13 });
        };
        let jev_cost = crate::money::reservation_for(
            *jev_rates,
            crate::money::bytes(body.len()) + ENVELOPE_TOKENS,
            0,
        )
        .map_err(|_hold_err| QuoteRefused::Overflow)?;

        // Fallback (JevFirst: first model only, one attempt, no repair): actual encoded request size,
        // using the same encoding path `walk_list` uses. Upper bound when the fallback lists more
        // than one model; exact for a single-model fallback.
        let first_model = fallback.models().first().ok_or(QuoteRefused::Overflow)?;
        let rates = first_model.rates().ok_or(QuoteRefused::Unpriced { model: *first_model })?;
        let request_bytes =
            crate::json::largest_first_request(fallback, user).map_err(|_encode_err| QuoteRefused::CannotEncode)?;
        let fallback_cost = crate::money::reservation_for(
            rates,
            crate::money::bytes(request_bytes),
            u64::from(fallback.max_tokens()),
        )
        .map_err(|_hold_err| QuoteRefused::Overflow)?;

        jev_cost.checked_add(fallback_cost).ok_or(QuoteRefused::Overflow)
    }
}
