//! The ONLY place a model exists (design section 6.1). Fields are private and the consts below are the only
//! public values, so a caller cannot make a model; a new model is a new const and nothing else changes.

use std::fmt;
use std::time::Duration;

/// Which door a model goes through. `Fixed` is an owner's constant answer: no request, no row.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Vendor {
    OpenRouter,
    OpenAi,
    Anthropic,
    TypeSafe,
    AssemblyAi,
    Fixed,
}

impl Vendor {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Vendor::OpenRouter => "openrouter",
            Vendor::OpenAi => "openai",
            Vendor::Anthropic => "anthropic",
            Vendor::TypeSafe => "typesafe",
            Vendor::AssemblyAi => "assemblyai",
            Vendor::Fixed => "fixed",
        }
    }
}

/// Part of a model's Display. A higher level only with a measured reason (design 6.1).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Reasoning {
    None,
    Minimal,
    Low,
    NotApplicable,
}

impl Reasoning {
    /// The word OpenRouter's `reasoning.effort` takes; `None` for a model that has no such setting.
    pub(crate) fn effort(self) -> Option<&'static str> {
        match self {
            Reasoning::None => Some("none"),
            Reasoning::Minimal => Some("minimal"),
            Reasoning::Low => Some("low"),
            Reasoning::NotApplicable => None,
        }
    }
}

/// What a chat model nobody has timed yet is given: the gateway's own idle limit, never a guess.
const GATEWAY: GiveUp = GiveUp::unmeasured(120, "the gateway's 120 s idle limit; no measurement yet");

/// One upload and one job run under ONE time limit, so it must outlast both: 2.2 GB at the 1 MB/s link rule (2,200 s,
/// the rule archive sizes its own drain by) plus the vendor's longest audio (36,000 s) at ten times the one measured
/// rate (0.011 s per audio second, assemblyai-probes.md:5; 396 s, x 10 = 3,960 s). It bounds a hang and nothing else,
/// and memo's `max_run` must cover it. `Measured` only after probe T3 has three or four lengths on both models.
const TRANSCRIBE: GiveUp = GiveUp::unmeasured(
    2_200 + 3_960,
    "2.2 GB upload at 1 MB/s plus a 10 h job at ten times the one measured rate (0.011 s per audio second); one measured point (probe T3)",
);

/// Why a bound is what it is. Flat 60/30/15 s totals killed live billed work in the speed branch, and a bound
/// sized by analogy is the same mistake, so an unmeasured chat model gets the gateway's own limit and any other
/// unmeasured bound names the stated limit it was derived from. A prompt states its own with `Prompt::give_up_after`.
///
/// Two constructors and no public arms: there is one spelling of "not measured" and it always says where the number came from, and a bound
/// with no seconds or no record behind it is refused where it is written (a const, a static), never after a call was paid for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GiveUp(Bound);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Bound {
    /// An observed bound rounded up to the unit, with the record that observed it.
    Measured { secs: u64, source: &'static str },
    /// A bound derived from a stated limit and never observed. `source` names that limit, as `Measured`'s names its record.
    Unmeasured { secs: u64, source: &'static str },
}

impl GiveUp {
    /// An observed bound: the slowest call seen at the size this bound is for, rounded up, and the record it was read from.
    pub const fn measured(secs: u64, record: &'static str) -> GiveUp {
        assert!(secs > 0, "a zero give-up would abandon every call");
        assert!(!record.is_empty(), "a give-up states the record it was measured on");
        GiveUp(Bound::Measured { secs, source: record })
    }

    /// A bound derived from a stated limit and never observed: `why` names the limit. Said as "unmeasured" in the record, which is the
    /// word `Prompt::give_up_after` could not write when it only had `measured`.
    pub const fn unmeasured(secs: u64, why: &'static str) -> GiveUp {
        assert!(secs > 0, "a zero give-up would abandon every call");
        assert!(!why.is_empty(), "an unmeasured give-up states the limit it was derived from");
        GiveUp(Bound::Unmeasured { secs, source: why })
    }

    pub(crate) fn duration(self) -> Duration {
        match self.0 {
            Bound::Measured { secs, .. } | Bound::Unmeasured { secs, .. } => Duration::from_secs(secs),
        }
    }

    /// Named in the log line of a call that hit the bound, so the reader sees where the number came from.
    pub(crate) fn source(self) -> &'static str {
        match self.0 {
            Bound::Measured { source, .. } | Bound::Unmeasured { source, .. } => source,
        }
    }
}

/// Reservation rates in micro-USD per million tokens (budget's unit, `usd.rs`). Built only here so no rate
/// is a silent zero: a zero rate would book a paid call as free. The constructors stay crate-private on purpose: a caller
/// reads a model's rates (`Model::rates`) and can never state one of its own, so the price table has one owner and it is this file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Rates {
    in_per_mtok: u64,
    out_per_mtok: u64,
    tiers: &'static [RateTier],
}

/// A provider price change applying to the whole request at this input size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct RateTier {
    minimum_input_tokens: u64,
    in_per_mtok: u64,
    out_per_mtok: u64,
}

impl Rates {
    pub(crate) const fn new(in_per_mtok: u64, out_per_mtok: u64) -> Rates {
        assert!(in_per_mtok > 0 && out_per_mtok > 0, "a zero rate would book a paid call as free");
        Rates { in_per_mtok, out_per_mtok, tiers: &[] }
    }

    /// For a vendor that bills input only (Jev): the output side is free by the vendor's own statement.
    pub(crate) const fn input_only(in_per_mtok: u64) -> Rates {
        assert!(in_per_mtok > 0, "a zero rate would book a paid call as free");
        Rates { in_per_mtok, out_per_mtok: 0, tiers: &[] }
    }

    const fn with_tiers(self, tiers: &'static [RateTier]) -> Self {
        let mut rest = tiers;
        while let [tier, tail @ ..] = rest {
            assert!(tier.minimum_input_tokens > 0 && tier.in_per_mtok > 0 && tier.out_per_mtok > 0, "a price tier needs a threshold and positive rates");
            rest = tail;
        }
        Self { tiers, ..self }
    }

    /// Largest rate reachable at or below the input-token upper bound. A later
    /// discount cannot lower a reservation whose actual token count is unknown.
    pub fn for_input(self, input_bound_tokens: u64) -> Self {
        let mut bound = Self { tiers: &[], ..self };
        for tier in self.tiers {
            if input_bound_tokens >= tier.minimum_input_tokens {
                bound.in_per_mtok = bound.in_per_mtok.max(tier.in_per_mtok);
                bound.out_per_mtok = bound.out_per_mtok.max(tier.out_per_mtok);
            }
        }
        bound
    }

    /// Highest input reservation rate across all input sizes, in micro-USD per million tokens.
    /// A caller without a token bound must cover every tier. Settlement uses the vendor's bill.
    pub fn in_per_mtok(self) -> u64 {
        self.for_input(u64::MAX).in_per_mtok
    }

    /// Highest output reservation rate across all input sizes; 0 for input-only billing.
    pub fn out_per_mtok(self) -> u64 {
        self.for_input(u64::MAX).out_per_mtok
    }
}

/// Micro-USD per hour of audio, the unit a transcriber bills in. Built only through `micro_usd_per_hour`, so the unit
/// is in the name and a zero rate cannot book a paid call as free.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct AudioRate {
    per_hour: u64,
}

impl AudioRate {
    pub(crate) const fn micro_usd_per_hour(per_hour: u64) -> AudioRate {
        assert!(per_hour > 0, "a zero rate would book a paid call as free");
        AudioRate { per_hour }
    }

    pub(crate) fn per_hour(self) -> u64 {
        self.per_hour
    }
}

/// How much a model reads. Jev reads bytes (its own caps, design 6.2), so it has no token window to state. A
/// transcriber's limits are the vendor's own, as data on the model: the hold is sized on `max_duration`, because the
/// caller does not state the audio's length and ai-client decodes nothing (design 2.4 item 10). Whether a model can
/// transcribe is read off this variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Context {
    Tokens(u64),
    Audio { max_bytes: u64, max_duration: Duration },
    NotApplicable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Billing {
    Metered(&'static Rates),
    /// Billed on the audio's duration, which only the vendor's finished job states.
    PerAudioHour(AudioRate),
    /// A fixed answer: no request, so there is nothing to bill.
    NotBilled,
}

/// Who trained a model. It is data on the model, set where the const is written, and never read off the slug: a check of independence that
/// guessed from text would pass a wrongly spelled slug (the unit test below holds each OpenRouter slug to its maker's prefix).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Maker {
    Anthropic,
    Inception,
    OpenAi,
    Upstage,
    AssemblyAi,
    TypeSafe,
    /// A fixed answer the owner wrote (the private row `decide` reports): no model made it, so it shares a maker with nothing.
    NoModel,
}

impl fmt::Display for Maker {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Maker::Anthropic => "anthropic",
            Maker::Inception => "inception",
            Maker::OpenAi => "openai",
            Maker::Upstage => "upstage",
            Maker::AssemblyAi => "assemblyai",
            Maker::TypeSafe => "typesafe",
            Maker::NoModel => "no model",
        })
    }
}

/// What a model can look at besides text. A page given to a model that cannot see one is refused where the prompt is built (`Prompt::new` over a `Picture`),
/// not by the vendor after the request is paid for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Sight {
    /// Text only.
    None,
    /// Takes an attached file (a PDF page) as well as text. Set from the vendor's own listing of input modalities, never from the model's name.
    Pictures,
}

/// A model and everything the client knows about it. Display is `"<slug>@<reasoning>"`, e.g.
/// `"inception/mercury-2.5@low"`; Jev has no reasoning setting and prints `"jev-1.13.0"`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Model {
    vendor: Vendor,
    maker: Maker,
    slug: &'static str,
    /// The name(s) the vendor puts in `model` on a reply to this slug, read from a real reply. OpenRouter's embeddings route drops the maker prefix
    /// (probe 2026-10-13: sent `openai/text-embedding-3-small`, got `text-embedding-3-small`); a chat model lists its own slug.
    reported_as: &'static [&'static str],
    reasoning: Reasoning,
    context: Context,
    give_up: GiveUp,
    billing: Billing,
    sight: Sight,
}

impl Model {
    pub(crate) fn vendor(&self) -> Vendor {
        self.vendor
    }

    /// Who trained it. A caller that wants a second opinion from a reader the worker's maker did not train asks `Prompt::independent_of`.
    pub fn maker(&self) -> Maker {
        self.maker
    }

    pub(crate) fn slug(&self) -> &'static str {
        self.slug
    }

    /// Model ID sent when calling the maker's own API directly (`api.openai.com` or `api.anthropic.com`).
    /// Computed from `(maker, slug)` rather than stored on `Model` so `size_of::<Model>()` stays compact.
    pub(crate) fn direct_slug(&self) -> Option<&'static str> {
        match (self.maker, self.slug) {
            (Maker::OpenAi, "openai/gpt-6-luna") => Some("gpt-6-luna"),
            (Maker::OpenAi, "openai/text-embedding-3-small") => Some("text-embedding-3-small"),
            (Maker::Anthropic, "anthropic/claude-haiku-5.5") => Some("claude-haiku-5-5"),
            (Maker::Anthropic, "anthropic/claude-sonnet-5.5") => Some("claude-sonnet-5-5"),
            _ => None,
        }
    }

    /// True when `served`, the name a reply gives, is a name the vendor is known to report for this model.
    /// Accepts exact OpenRouter/direct names as well as dated direct-provider snapshots (e.g.
    /// `gpt-6-luna-2026-09-01` or `claude-haiku-5-5-20260901`), while rejecting sibling variants such as
    /// `gpt-6-luna-mini`.
    pub(crate) fn reported_as(&self, served: &str) -> bool {
        if self.reported_as.contains(&served) {
            return true;
        }
        if let Some(direct) = self.direct_slug() {
            if served == direct {
                return true;
            }
            if let Some(suffix) = served.strip_prefix(direct).and_then(|rest| rest.strip_prefix('-')) {
                if is_date_suffix(suffix) {
                    return true;
                }
            }
        }
        false
    }

    pub(crate) fn reasoning(&self) -> Reasoning {
        self.reasoning
    }

    // `const` because `Prompt::new` refuses a transcriber at compile time.
    pub(crate) const fn context(&self) -> Context {
        self.context
    }

    pub(crate) fn give_up(&self) -> GiveUp {
        self.give_up
    }

    pub(crate) fn billing(&self) -> Billing {
        self.billing
    }

    /// Conservative reservation rates across every input size, in and out. `None` for a model billed another way (a transcriber by the audio hour, a fixed answer not at all), so a caller that
    /// sums the most a call can cost reads the price here and keeps no table of its own: a copy goes stale the day a rate moves, and a model with no token rate must
    /// make the sum unbounded, never cheap.
    pub fn rates(&self) -> Option<Rates> {
        match self.billing {
            Billing::Metered(rates) => Some(*rates),
            Billing::PerAudioHour(_) | Billing::NotBilled => None,
        }
    }

    // `const` because `Prompt::new` refuses a blind model for a `Picture` at compile time.
    pub(crate) const fn sight(&self) -> Sight {
        self.sight
    }
}

/// Purely numeric/hyphenated date stamp (e.g. `20260901` or `2026-09-01`), so dated snapshots
/// from direct OpenAI/Anthropic endpoints match their alias without admitting sibling variants.
fn is_date_suffix(suffix: &str) -> bool {
    let digits = suffix.bytes().filter(u8::is_ascii_digit).count();
    digits >= 8
        && suffix.bytes().all(|b| b.is_ascii_digit() || b == b'-')
        && suffix.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && suffix.bytes().last().is_some_and(|b| b.is_ascii_digit())
}

impl fmt::Display for Model {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.reasoning.effort() {
            Some(effort) => write!(f, "{}@{effort}", self.slug),
            None => f.write_str(self.slug),
        }
    }
}

/// Mercury 2.5 through OpenRouter: the cheap first writer.
// price: OpenRouter's model listing, read 2026-10-06: $0.04 in / $0.15 out per Mtok. A launch price, no end stated.
// context: the same listing, 260,000 tokens. Its supported efforts are high, medium, low, none: there is no `minimal`.
// sight: none. The same listing (read 2026-10-09) gives its input modalities as text only.
pub const MERCURY_2_5: Model = Model {
    vendor: Vendor::OpenRouter,
    maker: Maker::Inception,
    slug: "inception/mercury-2.5",
    reported_as: &["inception/mercury-2.5"],
    reasoning: Reasoning::Low,
    context: Context::Tokens(260_000),
    give_up: GiveUp::measured(10, "7,128 extraction calls: answered p99 7.4-7.9 s, 0.27% over 10 s (speed-branch evidence)"),
    billing: Billing::Metered(&Rates::new(40_000, 150_000)),
    sight: Sight::None,
};

/// Luna (`openai/gpt-6-luna`) through OpenRouter: the second writer.
// standard: https://openrouter.ai/api/v1/models/openai/gpt-6-luna/endpoints, read 2026-11-04.
// Reservation envelope across the listed routes: $0.20/$1.00 per Mtok below 272,000 input tokens,
// $0.40/$1.50 from that threshold (priority is the dearest route). Both prices change.
// No provider-price ceiling is sent, so a base-price quote cannot bound every eligible route.
// Settlement still uses the actual vendor bill, never this conservative envelope.
// context: the same listing, 1,050,000 tokens.
// sight: pictures. The listing (read 2026-10-09) gives its input modalities as text, image and file.
// give-up: 14 s is the slowest of 239 measured calls (13.6 s) rounded up. Those calls were Luna answering AFTER a
// Mercury hang, so the sample is the inputs Mercury hung on and not what a Luna-first call would see; 5 of 239 took
// over 10 s, and the margin over the slowest is 0.4 s. A longer call is cut off and settled Unknown, so re-measure if
// Luna ever runs first. This replaces the earlier "unresolved" (p50 2.7 s in one speed-branch record, 5.3 s recomputed
// from another).
pub const LUNA: Model = Model {
    vendor: Vendor::OpenRouter,
    maker: Maker::OpenAi,
    slug: "openai/gpt-6-luna",
    reported_as: &["openai/gpt-6-luna", "gpt-6-luna"],
    reasoning: Reasoning::Minimal,
    context: Context::Tokens(1_050_000),
    give_up: GiveUp::measured(14, "239 Luna calls after a Mercury hang (2026-10-01 Atlitlan and Hennepin runs), all answered: p50 3.65 s, p99 10.5 s, max 13.6 s, 0 failures; session records model-timeouts-2026-10-01/{atl,ed}.chat.json"),
    billing: Billing::Metered(&Rates::new(200_000, 1_000_000).with_tiers(&[RateTier { minimum_input_tokens: 272_000, in_per_mtok: 400_000, out_per_mtok: 1_500_000 }])),
    sight: Sight::Pictures,
};

/// Haiku 5.5 through OpenRouter: the first rater (fewest good items wrongly skipped: 84 per 1,000 against Mercury's 182),
/// and SECOND behind Mercury as the judge behind Jev: on decision D23-1's human-labelled admission set it scored 28 and 27
/// of 36 against Mercury's 29 to 31 (rerun 2026-10-07), under the bar of 29. It is the steadier of the two (4 of 40 verdicts
/// flipped between runs against Mercury's 10 of 31; no refusals), so revisit when same_claim and fits have their own human labels.
/// Not on `READ_PAGE`: it declined pages that hold leads (page-read rerun, 2026-10-07: 10 of 48 calls, 6 on pages with leads).
// standard: https://openrouter.ai/api/v1/models/anthropic/claude-haiku-5.5/endpoints, read 2026-11-04.
// Reservation envelope across the listed routes: $0.11/$0.55 per Mtok below 100,000 input tokens,
// $0.55/$2.75 from that threshold (regional routes are the dearest). The old flat base rate
// under-held the live group-answer receipt a3faa4b8-ad83-4f96-9f52-a6d3bf69b063:
// $0.030595 reserved, $0.070101 stated. The receipt alone does not identify the serving route.
// sight: pictures. The listing (read 2026-10-09) gives its input modalities as text, image and file.
// context: the same listing, 1,000,000 tokens. Its supported efforts are max, xhigh, high, medium, low: the listing has no
// `minimal` (Luna's listing has none either). The rating and page-read reruns sent `minimal` and OpenRouter accepted it, so
// the const matches the setting the placement was measured at; the claim rerun sent `low`. Whether the two differ at the
// vendor is unmeasured (average thinking tokens: 62 at `minimal` on the rating prompt, 10 at `low` on the claim prompt).
// give-up: 10 s is the slowest of 2,110 measured calls (9.8 s, the 11,337-token Marin events page) rounded up. The other
// 2,062 calls, all short prompts, topped out at 6.7 s with p99 4.3 s; 0 failures. One day, one laptop, 24 calls in flight,
// and the margin on the long page is 0.2 s, so re-measure on the first paid run. A prompt that sends tens of thousands of tokens sits in the
// tail of this and states its own bound with `Prompt::give_up_after` (the supervisor's review: 41,500 tokens, 2 of 8 cut at 10 s).
pub const HAIKU_5_5: Model = Model {
    vendor: Vendor::OpenRouter,
    maker: Maker::Anthropic,
    slug: "anthropic/claude-haiku-5.5",
    reported_as: &["anthropic/claude-haiku-5.5", "claude-haiku-5.5"],
    reasoning: Reasoning::Minimal,
    context: Context::Tokens(1_000_000),
    give_up: GiveUp::measured(10, "2,110 Haiku 5.5 calls on 2026-10-07 (focus rating, carpool claim and page-read reruns), 0 failures: 2,062 short-prompt calls p99 4.3 s, max 6.7 s; 48 page reads max 9.8 s; raw call files are session scratch, not in the repo"),
    billing: Billing::Metered(&Rates::new(110_000, 550_000).with_tiers(&[RateTier { minimum_input_tokens: 100_000, in_per_mtok: 550_000, out_per_mtok: 2_750_000 }])),
    sight: Sight::Pictures,
};

/// Sonnet 5.5 through OpenRouter: the stronger writer, for code a model writes once and a program keeps (group-summary's script writer).
/// Chosen by the founder, 2026-10-20, "go" to "Yes to Sonnet for the script writer?". Nothing has measured it on any prompt here yet.
// standard: https://openrouter.ai/api/v1/models/anthropic/claude-sonnet-5.5/endpoints, read 2026-11-04.
// Regional-route reservation envelope: $2.20 in / $11.00 out per Mtok; standard routes bill $2.00/$10.00.
// context: the same listing, 1,000,000 tokens; 128,000 out at most.
// sight: pictures. The listing gives its input modalities as text, image and file.
// reasoning: `minimal`, because a higher level needs a measured reason (the rule on `Reasoning`) and none exists. The listing names
// `reasoning_effort` among its parameters; Haiku 5.5's listing has no `minimal` either and OpenRouter accepted it.
// give-up: the gateway's limit, as for every chat model nobody has timed (`GATEWAY`).
pub const SONNET_5_5: Model = Model {
    vendor: Vendor::OpenRouter,
    maker: Maker::Anthropic,
    slug: "anthropic/claude-sonnet-5.5",
    reported_as: &["anthropic/claude-sonnet-5.5", "claude-sonnet-5.5"],
    reasoning: Reasoning::Minimal,
    context: Context::Tokens(1_000_000),
    give_up: GATEWAY,
    billing: Billing::Metered(&Rates::new(2_200_000, 11_000_000)),
    sight: Sight::Pictures,
};

/// Solar Mini 4.5 (`upstage/solar-mini-4-5`) through OpenRouter: single first-party Upstage endpoint for
/// fast, low-cost structured pair judgments (`same_claim` and `opposes`, 20x cheaper than `HAIKU_5_5`).
// standard: https://openrouter.ai/api/v1/models/upstage/solar-mini-4-5/endpoints, read 2026-12-14.
// Single route (Upstage): $0.01 in / $0.04 out per Mtok, 524,288 context, text-only (`Sight::None`).
// Evaluated 2026-12-15 (docs/audits/2026-12-15-sub-luna-model-bakeoff.md): beat `HAIKU_5_5` on both
// `gpt-6.2-sol` (13-11) and `claude-opus-5.5` (13-12) across 300 stratified pairs (Track A4), then ran
// 1,915 live calls in Track B E2E for $0.0155 with 0 fallbacks and 0 declines.
pub const SOLAR_MINI_4_5: Model = Model {
    vendor: Vendor::OpenRouter,
    maker: Maker::Upstage,
    slug: "upstage/solar-mini-4-5",
    reported_as: &["upstage/solar-mini-4-5"],
    reasoning: Reasoning::None,
    context: Context::Tokens(524_288),
    give_up: GiveUp::measured(10, "600 Track A4 comparison calls on Upstage (2026-12-15): p50 0.67 s, p95 2.14 s, 0 failures; plus 1,915 live Track B E2E calls with 0 fallbacks"),
    billing: Billing::Metered(&Rates::new(10_000, 40_000)),
    sight: Sight::None,
};

/// A model that turns text into a vector, and only that. Its own type, with no public way to read the `Model` inside, so an embedding model cannot be put in a
/// `Prompt` (it would be asked to write JSON and fail after the hold was booked) and a writing model cannot be handed to `embed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Embedding(Model);

impl Embedding {
    pub(crate) fn model(&self) -> &Model {
        &self.0
    }

    /// The most texts one `embed` call takes. The vendor's own array limit (2,048 inputs), kept as ours so a longer list is refused free.
    pub const MOST_TEXTS: usize = 2_048;

    /// How long one `embed` call waits for the vendor's answer before it gives up (120 s for `TEXT_EMBEDDING_3_SMALL` today): a configured limit, not a measured time. It
    /// times the request alone; booking the hold before it and settling the receipt after it are outside it, so it is not the longest a whole `embed` call can take.
    pub fn give_up(&self) -> Duration {
        self.0.give_up().duration()
    }

    /// The longest one text may be, in bytes: the model's context in tokens times four, a policy ceiling and not a proof that a text of that length fits
    /// (the vendor's 400 for one that does not is an `OnOurSide` ending, after the hold).
    pub(crate) fn largest_text(&self) -> usize {
        match self.0.context() {
            Context::Tokens(window) => usize::try_from(window).unwrap_or(usize::MAX).saturating_mul(4),
            Context::Audio { .. } | Context::NotApplicable => 0,
        }
    }
}

impl fmt::Display for Embedding {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}

/// OpenAI's `text-embedding-3-small` through OpenRouter: 1,536 numbers per text, cosine.
// price: OpenRouter's model listing, read 2026-10-13: $0.02 in per Mtok, no output price (an embedding has no output tokens). The session record of the
// meaning probe (search/MEANING.md) booked 2,959 texts at about 35 tokens each for $0.0021, which is the same rate.
// context: the model's own limit, 8,191 tokens per text (OpenAI's model page).
// give-up: the gateway's idle limit, because no embedding call has been timed through this client yet; the first paid run is what measures it.
pub const TEXT_EMBEDDING_3_SMALL: Embedding = Embedding(Model {
    vendor: Vendor::OpenRouter,
    maker: Maker::OpenAi,
    slug: "openai/text-embedding-3-small",
    reported_as: &["text-embedding-3-small"],
    reasoning: Reasoning::NotApplicable,
    context: Context::Tokens(8_191),
    give_up: GATEWAY,
    billing: Billing::Metered(&Rates::input_only(20_000)),
    sight: Sight::None,
});

/// Universal-3.5 Pro through AssemblyAI (not OpenRouter): the more expensive transcriber, 18 languages.
// price: assemblyai.com/pricing, per audio hour, $0.21, billed pro-rated to the second. Carried from the vendor fact sheet,
// not re-read: the day's probe spend (about $0.10) is consistent with it and does not test it (T4).
// slug: "universal-3-5-pro", CONFIRMED by a real job on 2026-10-06 (docs/audits/2026-10-06-assemblyai-probes.md:6).
// limits: 2.2 GB and 10 hours, carried from the vendor's FAQ.
pub const UNIVERSAL_3_5_PRO: Model = Model {
    vendor: Vendor::AssemblyAi,
    maker: Maker::AssemblyAi,
    slug: "universal-3-5-pro",
    reported_as: &["universal-3-5-pro"],
    reasoning: Reasoning::NotApplicable,
    context: Context::Audio { max_bytes: 2_200_000_000, max_duration: Duration::from_secs(36_000) },
    give_up: TRANSCRIBE,
    billing: Billing::PerAudioHour(AudioRate::micro_usd_per_hour(210_000)),
    sight: Sight::None,
};

/// Universal-2 through AssemblyAI: the cheap transcriber, 99 languages.
// price: assemblyai.com/pricing, per audio hour, $0.15. The slug was accepted by two real jobs (assemblyai-probes.md:4).
// Limits as above.
pub const UNIVERSAL_2: Model = Model {
    vendor: Vendor::AssemblyAi,
    maker: Maker::AssemblyAi,
    slug: "universal-2",
    reported_as: &["universal-2"],
    reasoning: Reasoning::NotApplicable,
    context: Context::Audio { max_bytes: 2_200_000_000, max_duration: Duration::from_secs(36_000) },
    give_up: TRANSCRIBE,
    billing: Billing::PerAudioHour(AudioRate::micro_usd_per_hour(150_000)),
    sight: Sight::None,
};

/// Jev, pinned: an alias moves and a moved model is a different thing than the one a cut was measured on (R99 (4)).
/// NOT pub: no prompt can name it. An `Answered.answered_by` can still be it.
// rate: the TypeSafe docs, $42 per BILLION input tokens, output free. The docs call the price "adjusting".
pub(crate) const JEV_1_13: Model = Model {
    vendor: Vendor::TypeSafe,
    maker: Maker::TypeSafe,
    slug: "jev-1.13.0",
    reported_as: &["jev-1.13.0"],
    reasoning: Reasoning::NotApplicable,
    context: Context::NotApplicable,
    give_up: GiveUp::measured(3, "16,762 Jev calls (rev 15 record): p99 0.4-0.8 s, observed max 2.19 s, rounded up to the unit; J4 burst of 120 concurrent calls: p50 251 ms, max 334 ms"),
    billing: Billing::Metered(&Rates::input_only(42_000)),
    sight: Sight::None,
};

/// The row a check's fixed answer reports as its answerer. Never sent anywhere.
pub(crate) const FIXED_ANSWER: Model = Model {
    vendor: Vendor::Fixed,
    maker: Maker::NoModel,
    slug: "fixed-answer",
    reported_as: &["fixed-answer"],
    reasoning: Reasoning::NotApplicable,
    context: Context::NotApplicable,
    give_up: GATEWAY,
    billing: Billing::NotBilled,
    sight: Sight::None,
};

#[cfg(test)]
mod tests {
    use super::*;

    const WRITERS: [Model; 3] = [MERCURY_2_5, LUNA, HAIKU_5_5];
    const ON_OPENROUTER: [Model; 5] = [MERCURY_2_5, LUNA, HAIKU_5_5, SONNET_5_5, SOLAR_MINI_4_5];

    /// The maker is typed data, so a const written with the wrong one would turn independence off with no sign. Every OpenRouter slug names its
    /// maker before the slash; this holds the typed field to it.
    #[test]
    fn an_openrouter_models_maker_is_the_one_its_slug_names() {
        for model in ON_OPENROUTER {
            let Some((named, _)) = model.slug().split_once('/') else { panic!("{} has no maker before a slash", model.slug()) };
            let expected = match model.maker() {
                Maker::Anthropic => "anthropic",
                Maker::Inception => "inception",
                Maker::OpenAi => "openai",
                Maker::Upstage => "upstage",
                other => panic!("{} is on OpenRouter and its maker {other} has no prefix there", model.slug()),
            };
            assert_eq!(named, expected, "{} carries the wrong maker", model.slug());
        }
    }

    #[test]
    fn the_three_writers_have_three_makers_and_a_model_shares_one_with_itself() {
        let makers: Vec<Maker> = WRITERS.iter().map(Model::maker).collect();
        assert_eq!(makers, [Maker::Inception, Maker::OpenAi, Maker::Anthropic]);
        assert_eq!(HAIKU_5_5.maker(), HAIKU_5_5.maker());
        assert_ne!(HAIKU_5_5.maker(), LUNA.maker());
    }

    #[test]
    fn the_other_consts_name_their_makers() {
        assert_eq!(UNIVERSAL_3_5_PRO.maker(), Maker::AssemblyAi);
        assert_eq!(UNIVERSAL_2.maker(), Maker::AssemblyAi);
        assert_eq!(JEV_1_13.maker(), Maker::TypeSafe);
        assert_eq!(FIXED_ANSWER.maker(), Maker::NoModel);
    }

    #[test]
    fn every_openai_and_anthropic_model_has_a_direct_slug() {
        for model in [LUNA, HAIKU_5_5, SONNET_5_5, *TEXT_EMBEDDING_3_SMALL.model()] {
            assert!(model.direct_slug().is_some(), "{} is missing a direct_slug mapping", model.slug());
        }
        assert!(MERCURY_2_5.direct_slug().is_none());
        assert!(SOLAR_MINI_4_5.direct_slug().is_none());
    }
}
