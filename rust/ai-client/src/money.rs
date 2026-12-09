//! Money, written once: tokens times a rate into budget's `Usd`, and the holds both verbs size.

use std::time::Duration;

use budget::{CallCost, Hold, HoldError, MissFactor, Price, Split, Usd};

use crate::models::{Billing, Context, Model, Rates};

/// What a reply costs: budget's opaque `CallCost` and, beside it, the figure it was built from. Budget gives no way to read a number back out of a
/// `CallCost`, and the call's span says the figure, so this one type builds both and the span cannot say something other than what budget settles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Bill {
    call: CallCost,
    /// `None` when the cost is `unknown` and stays counted at its hold: a missing figure is not a free call.
    figure: Option<Usd>,
}

impl Bill {
    /// A zero is budget's `unknown`, as `CallCost::stated` makes it, so it has no figure here either.
    pub(crate) fn stated(usd: Usd) -> Bill {
        Bill {
            call: CallCost::stated(usd),
            figure: (usd != Usd::ZERO).then_some(usd),
        }
    }

    /// Cost computed from our own rate table because the vendor response states usage/duration
    /// rather than a dollar figure. Settled via `CallCost::at_price` so `budget` records `listed = true`
    /// and `Sum::is_confirmed()` never mistakes an estimate for a provider-stated invoice.
    /// Zero becomes `unknown`, matching `stated`.
    pub(crate) fn listed(usd: Usd) -> Bill {
        match Price::new(usd) {
            Ok(price) => Bill {
                call: CallCost::at_price(price),
                figure: Some(usd),
            },
            Err(_) => Bill::unknown(),
        }
    }

    pub(crate) fn unknown() -> Bill {
        Bill {
            call: CallCost::unknown(),
            figure: None,
        }
    }

    pub(crate) fn call(self) -> CallCost {
        self.call
    }

    pub(crate) fn micro_usd(self) -> Option<u64> {
        self.figure.map(Usd::micro_usd)
    }
}

/// A byte count as budget-sized tokens. `usize` is 64 bits wide on every target this runs on, so the saturation is
/// never reached; it is there so the conversion has no cast.
pub(crate) fn bytes(len: usize) -> u64 {
    u64::try_from(len).unwrap_or(u64::MAX)
}

/// What one attached page is held at, in input tokens. DECLARED, not proved: a PDF page is turned into text and page images by the vendor, so its
/// tokens are not its bytes. Live check 2026-10-09 (docs/audits/2026-10-09-ocr.md): five one-page scans of 29 to 89 KB were 1,878 to 2,351
/// `usage.prompt_tokens` (Haiku 5.5 the larger, 2,279 to 2,351; Luna 1,878), and this is twice the largest. A page that bills more than its hold
/// is budget's overrun, which alerts; the hold is not a measure of any page.
pub(crate) const PICTURE_HOLD_TOKENS: u64 = 4_800;

/// `tokens x rate`, rounded UP, in budget's unit. The only failure is budget's own `Overflow`.
pub(crate) fn micro(tokens: u64, per_mtok: u64) -> Result<Usd, HoldError> {
    let n = (u128::from(tokens) * u128::from(per_mtok)).div_ceil(1_000_000);
    let Ok(n) = u64::try_from(n) else { return Err(HoldError::Overflow) };
    match Usd::from_micro_usd(n) {
        Ok(usd) => Ok(usd),
        Err(_) => Err(HoldError::Overflow),
    }
}

/// The hold for one request: an upper bound on its cost, because a hold is what an unknown close keeps counted.
/// `input_bound_tokens` is bytes plus the vendor's fixed envelope (a token is never less than one byte, so bytes
/// bound tokens). `max_out_tokens` is the cap that is both SENT and priced: reasoning headroom is never added on
/// top, since a runaway reply would then bill more than was admitted (speed branch: 2.5x). Jev's output is free, so
/// its rates make `enforced` zero and the whole hold the input bound.
pub(crate) fn hold_for(rates: Rates, input_bound_tokens: u64, max_out_tokens: u64) -> Result<Hold, HoldError> {
    Hold::split(token_costs(rates, input_bound_tokens, max_out_tokens)?)
}

pub(crate) fn reservation_for(rates: Rates, input_bound_tokens: u64, max_out_tokens: u64) -> Result<Usd, HoldError> {
    let parts = token_costs(rates, input_bound_tokens, max_out_tokens)?;
    parts.estimated.checked_add(parts.enforced).ok_or(HoldError::Overflow)
}

fn token_costs(rates: Rates, input_bound_tokens: u64, max_out_tokens: u64) -> Result<Split, HoldError> {
    let rates = rates.for_input(input_bound_tokens);
    Ok(Split {
        estimated: micro(input_bound_tokens, rates.in_per_mtok())?,
        enforced: micro(max_out_tokens, rates.out_per_mtok())?,
        miss: MissFactor::from_per_mille(0),
    })
}

/// `seconds x rate per hour`, rounded UP, in budget's unit. A transcriber bills pro-rated to the second.
pub(crate) fn audio_micro(seconds: u64, per_hour: u64) -> Result<Usd, HoldError> {
    let n = (u128::from(seconds) * u128::from(per_hour)).div_ceil(3_600);
    let Ok(n) = u64::try_from(n) else { return Err(HoldError::Overflow) };
    match Usd::from_micro_usd(n) {
        Ok(usd) => Ok(usd),
        Err(_) => Err(HoldError::Overflow),
    }
}

/// The hold for one transcription: the most expensive `min(at_most, max_duration) x rate` on the list. The caller
/// states the longest it will pay to hear and ai-client reads no length from the bytes, so that stated length, cut at
/// the vendor's own maximum, is the only upper bound there is; one job serves the whole list, so the most expensive
/// model bounds it. A size-only hold would be wrong, since a low-bitrate file is many hours in few bytes, and one
/// under-sized hold marks budget's cap overrun and stops all spending. Billing is by the second, so a fraction of a
/// second counts as the whole one. `Err` for a model that is not a transcriber.
pub(crate) fn hold_for_audio(models: &[Model], at_most: Duration) -> Result<Hold, HoldError> {
    Hold::split(Split { estimated: audio_cost(models, at_most)?, enforced: Usd::ZERO, miss: MissFactor::from_per_mille(0) })
}

/// What the dearest model on the list would bill for `at_most` of audio, cut at that model's own maximum: the figure the hold is sized on, and
/// the one `Transcriber::max_cost` tells a caller so it can ask the money before it downloads the audio.
pub(crate) fn audio_cost(models: &[Model], at_most: Duration) -> Result<Usd, HoldError> {
    let stated = at_most.as_secs() + u64::from(at_most.subsec_nanos() > 0);
    let mut most = Usd::ZERO;
    for model in models {
        let (Context::Audio { max_duration, .. }, Billing::PerAudioHour(rate)) = (model.context(), model.billing()) else {
            return Err(HoldError::Zero);
        };
        most = most.max(audio_micro(stated.min(max_duration.as_secs()), rate.per_hour())?);
    }
    Ok(most)
}

/// What a cost money cannot say is held as: four billion dollars. It cannot happen for a real list (a ten-hour recording is cents), and a gate
/// that asks the money for it is never admitted, which is the safe way for an impossible sum to be wrong.
pub(crate) const CEILING: Usd = Usd::dollars(u32::MAX);

/// A vendor-stated dollar figure as micro-USD, rounded UP so a stated cost is never booked below what was
/// charged. Through decimal text and integers: a float cast would round the way the machine likes.
pub(crate) fn dollars_to_micro(dollars: f64) -> Option<u64> {
    if !dollars.is_finite() || !(0.0..=1_000_000.0).contains(&dollars) {
        return None;
    }
    let text = format!("{dollars:.9}");
    let (whole, fraction) = text.split_once('.')?;
    let (Ok(whole), Ok(fraction)) = (whole.parse::<u128>(), fraction.parse::<u128>()) else {
        return None;
    };
    let nano = whole * 1_000_000_000 + fraction;
    let Ok(micro) = u64::try_from(nano.div_ceil(1_000)) else {
        return None;
    };
    Some(micro)
}
