//! Every span ai-client emits, named here and nowhere else (the organs' span rule, `ci` OC-9), so one list says what leaves this crate. Typed
//! fields only: names, fixed words and ids. Never a prompt, an input, a reply, a key or an address.

use crate::attempt::{Answerer, Spec};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Span {
    /// One paid request, from the moment `attempt` hands it to its task to the moment the task is done with it, so it holds the wait for
    /// money, the vendor's own time and the settling. A `json` call that needed a repair ask, or a `decide` that asked Jev and then its
    /// fallback, makes one of these for each request, because each is one `budget.pay` and one receipt. The trace exporter carries spans
    /// and never events (`ai_client.attempt`, `ai_client.tokens`), so this span is all of this crate that a collector sees.
    Call,
}

impl Span {
    pub(crate) const fn name(self) -> &'static str {
        match self {
            Span::Call => "ai_client.call",
        }
    }
}

/// The span of one paid request. `operation` says whose request it was: `decide` is Jev's, `json` and `json_repair` a writing model's (a
/// check's fallback is one of those), `embed` and `transcribe` their own. `asked` is the name of the check or prompt that asked (for a check's
/// fallback, the check), and is absent for `embed` and `transcribe`, which are asked by a model and bytes and name nothing. `model` is the one
/// the request went to (for `transcribe`, the lead of the list: the whole list is one job).
///
/// `answerer` is `jev` or `fallback` on the requests of a `decide` and absent on every other request. A check's fallback is asked only when
/// Jev's pick did not stand, so a `fallback` span under a `decide` means the fallback answered; a `decide` with only a `jev` span was answered
/// by Jev, or by the check's fixed answer, which asks nobody and makes no span.
///
/// `outcome` and `paid_ref` are filled when the attempt ends, and `paid_ref` only when a row was booked. `cost_micro_usd` is filled only on a
/// request that was answered and whose cost is a figure: one the vendor stated, or Jev's rate times the input tokens it counted. A request that
/// failed, or whose reply stated none, has no figure on the span and is counted at its hold; the ledger's row under `paid_ref` holds what the
/// call cost either way.
pub(crate) fn call(spec: &Spec) -> tracing::Span {
    use tracing::field::Empty;
    tracing::info_span!(
        Span::Call.name(),
        operation = spec.operation,
        vendor = spec.model.vendor().label(),
        model = %spec.model,
        asked = spec.asked,
        answerer = spec.answerer.map(Answerer::word),
        outcome = Empty,
        paid_ref = Empty,
        cost_micro_usd = Empty
    )
}
