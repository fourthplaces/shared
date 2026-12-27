//! The embedding verb. Free until the hold: the list, the sizes, the window and the key are checked first. Then ONE paid attempt and one receipt for the
//! whole list. There is no second model and no repair ask: a reply that is not one vector per text is `Unreadable`, and a caller does not retry on top.

use std::sync::Arc;

use budget::{PaidRef, Spend};

use crate::answer::{Answered, EmbedReason, OurSide, Unanswered};
use crate::attempt::{attempt, Attempt, Ctx, Gone, Spec};
use crate::call::Watch;
use crate::client::{AiClient, Inner};
use crate::models::{Billing, Embedding, Model, Vendor};
use crate::money::{bytes, hold_for};
use crate::vendor::{EmbedCall, EmbedReply, Ending};

/// One vector per text, in the order the texts were given, all of one width. The count equals the number of texts: the verb checks it, so a caller does not.
#[derive(Debug, Clone, PartialEq)]
pub struct Vectors {
    rows: Vec<Vec<f32>>,
}

impl Vectors {
    pub fn into_rows(self) -> Vec<Vec<f32>> {
        self.rows
    }
}

/// The request's own words around the texts (the model name, the field names, the privacy setting), counted as tokens on top of the texts' bytes.
const ENVELOPE_TOKENS: u64 = 200;

fn ended(reason: EmbedReason, receipts: Vec<PaidRef>) -> Result<Answered<Vectors>, Unanswered<EmbedReason>> {
    Err(Unanswered::new(reason, receipts))
}

pub(crate) async fn call_embed(client: &AiClient, model: &Embedding, texts: &[&str], spend: &Spend, watch: &Watch) -> Result<Answered<Vectors>, Unanswered<EmbedReason>> {
    let mut gone = Gone::new();
    let ctx = Ctx { client, spend, gone: &gone, watch };
    let end = embed(&ctx, model, texts).await;
    gone.finish();
    end
}

async fn embed(ctx: &Ctx<'_>, embedding: &Embedding, texts: &[&str]) -> Result<Answered<Vectors>, Unanswered<EmbedReason>> {
    let inner = ctx.client.inner();
    let model = embedding.model();
    let receipts: Vec<PaidRef> = Vec::new();

    if texts.is_empty() {
        return ended(EmbedReason::OnOurSide(OurSide::NO_TEXTS), receipts);
    }
    if texts.len() > Embedding::MOST_TEXTS {
        return ended(EmbedReason::InputTooBig, receipts);
    }
    // The vendor refuses an empty string with a 400 after the hold is booked, which would read as OUR fault; the caller is told first, free.
    if texts.iter().any(|text| text.is_empty()) {
        return ended(EmbedReason::OnOurSide(OurSide::EMPTY_TEXT), receipts);
    }
    let largest = embedding.largest_text();
    if texts.iter().any(|text| text.len() > largest) {
        return ended(EmbedReason::InputTooBig, receipts);
    }
    let vendor = inner.embedder.vendor_for(model);
    if inner.windows.is_shut(vendor) {
        return ended(EmbedReason::OnOurSide(OurSide::WINDOW_SHUT), receipts);
    }
    if let Err(why) = inner.embedder.ready_for(model) {
        return ended(EmbedReason::OnOurSide(why), receipts);
    }

    let call = EmbedCall { model: *model, texts: texts.iter().map(|text| (*text).to_owned()).collect() };
    let body = match inner.embedder.encode(&call) {
        Ok(bytes) => bytes,
        Err(why) => return ended(EmbedReason::OnOurSide(why), receipts),
    };
    let Billing::Metered(rates) = model.billing() else {
        return ended(EmbedReason::OnOurSide(OurSide::NO_RATES), receipts);
    };
    // A token is never less than one byte, so the body's bytes bound the input tokens. An embedding has no output tokens, so the hold is the input side alone.
    let held_in_tokens = bytes(body.len()).saturating_add(ENVELOPE_TOKENS);
    let Ok(hold) = hold_for(*rates, held_in_tokens, 0) else {
        return ended(EmbedReason::OnOurSide(OurSide::HOLD_UNSIZED), receipts);
    };

    let embedder = Arc::clone(&inner.embedder);
    let model_sent = *model;
    ctx.watch.started(1);
    let made = attempt(ctx, Spec { vendor, model: *model, give_up: model.give_up(), hold, operation: "embed", asked: None, answerer: None, request: 1 }, move || async move {
        embedder.send(model_sent, body).await
    })
    .await;

    let end = finish_embed(inner, vendor, model, texts, held_in_tokens, receipts, made);
    ctx.watch.ended(1, &end);
    end
}

/// What the paid attempt came to, as an ending. Written apart from the attempt so the observer is told once, for every way it can end.
fn finish_embed(inner: &Inner, vendor: Vendor, model: &Model, texts: &[&str], held_in_tokens: u64, mut receipts: Vec<PaidRef>, made: Attempt<EmbedReply>) -> Result<Answered<Vectors>, Unanswered<EmbedReason>> {
    match made {
        Attempt::Refused(stop) => ended(stop.into_embed_reason(), receipts),
        Attempt::Lost => ended(EmbedReason::OnOurSide(OurSide::ATTEMPT_LOST), receipts),
        Attempt::Failed { ending, paid_ref } => {
            receipts.push(paid_ref);
            match ending {
                Ending::World => ended(EmbedReason::RetryAfter, receipts),
                Ending::Unreadable => ended(EmbedReason::Unreadable, receipts),
                Ending::TooBig => ended(EmbedReason::InputTooBig, receipts),
                Ending::Ours { why, shut } => {
                    if shut {
                        inner.windows.shut(vendor, &inner.clock);
                    }
                    tracing::error!(name: "ai_client.account", vendor = vendor.label(), why = why.words());
                    ended(EmbedReason::OnOurSide(why), receipts)
                }
                Ending::Cancelled => ended(EmbedReason::BudgetStopped(budget::Stopped::Cancelled), receipts),
            }
        }
        Attempt::Replied { reply, paid_ref } => {
            receipts.push(paid_ref);
            match reply.usage {
                Some(used) => tracing::info!(
                    name: "ai_client.tokens",
                    operation = "embed",
                    model = %model,
                    paid_ref = %paid_ref.uuid(),
                    held_in_tokens,
                    used_in_tokens = used.input_tokens,
                ),
                None => tracing::warn!(name: "ai_client.usage_missing", operation = "embed", model = %model, paid_ref = %paid_ref.uuid(), held_in_tokens),
            }
            if reply.served_as.as_deref().is_some_and(|served| !model.reported_as(served)) {
                return ended(EmbedReason::OnOurSide(OurSide::SERVED_ANOTHER_MODEL), receipts);
            }
            if reply.vectors.len() != texts.len() {
                return ended(EmbedReason::Unreadable, receipts);
            }
            Ok(Answered::new(Vectors { rows: reply.vectors }, *model, receipts))
        }
    }
}
