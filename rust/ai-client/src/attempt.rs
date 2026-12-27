//! One paid request, written once for all three verbs (design 7.3).
//!
//! A paid call is never abandoned mid-way. Budget's own contract is that dropping the `pay` future "abandons the
//! await, never the reserve, call or settle", so a caller that is dropped would leave a paid row nobody holds a
//! `PaidRef` for. So each attempt runs in a task the client owns: the request is serialised to owned bytes first so
//! it is `'static`, the task still settles when the caller is gone, and it says so in telemetry with the row's id.
//! Nothing else starts after that: the caller's future was the loop, so a dropped caller starts no second attempt
//! (no next model, no fallback after a Jev request).
//!
//! The task is the caller's in one more way: it runs inside the call's own span (`ai_client.call`, one for each paid
//! request), which is a child of the caller's tracing span (design 7.3), so the spans and events a call makes are
//! descendants of the caller's span. This is the only place ai-client starts a task.

use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use budget::{Hold, MeteredFailure, MeteredReply, PayError, PaidRef, Spend};
use tokio::sync::oneshot;
use tracing::Instrument as _;

use crate::call::{CallEvent, Watch};
use crate::client::AiClient;
use crate::models::{GiveUp, Model, Vendor};
use crate::span;
use crate::vendor::{Ending, Priced, RequestFailed};

/// Set when the caller's future is dropped before the call finished. A call that finishes calls `finish`, so only a
/// drop in the middle of a call raises the flag.
pub(crate) struct Gone {
    flag: Arc<AtomicBool>,
    finished: bool,
}

impl Gone {
    pub(crate) fn new() -> Gone {
        Gone { flag: Arc::new(AtomicBool::new(false)), finished: false }
    }

    pub(crate) fn finish(&mut self) {
        self.finished = true;
    }
}

impl Drop for Gone {
    fn drop(&mut self) {
        if !self.finished {
            self.flag.store(true, Ordering::Release);
        }
    }
}

/// What one call carries from its caller down to every paid request it makes: the process (vendors, windows, clock), the caller's money, and
/// whether the caller is still there. One value so a request is asked the same way from every verb.
pub(crate) struct Ctx<'a> {
    pub(crate) client: &'a AiClient,
    pub(crate) spend: &'a Spend,
    pub(crate) gone: &'a Gone,
    pub(crate) watch: &'a Watch,
}

/// Why budget said no. Money is an ending, never a failure.
pub(crate) enum Stop {
    OutOfMoney(budget::Exhausted),
    Stopped(budget::Stopped),
}

pub(crate) enum Attempt<R> {
    Replied { reply: R, paid_ref: PaidRef },
    /// The request was paid for and gave no reply. The vendor file that read the failure already decided what it means
    /// for the call and what budget books.
    Failed { ending: Ending, paid_ref: PaidRef },
    /// No request was made, so no row.
    Refused(Stop),
    /// The task carrying the attempt died. Budget's own guard closes the row; nothing here knows its id.
    Lost,
}

pub(crate) struct Spec {
    pub(crate) vendor: Vendor,
    pub(crate) model: Model,
    /// The bound this attempt runs under: the model's own, or the prompt's when the prompt states one (`Prompt::give_up_after`).
    pub(crate) give_up: GiveUp,
    pub(crate) hold: Hold,
    /// The GenAI operation name telemetry carries: `json` for a writing call, `json_repair` for the one repair ask after an unreadable reply, `chat` and `chat_repair` for the same two in a conversation, `decide` for Jev's, `embed` and `transcribe` for their own.
    pub(crate) operation: &'static str,
    /// The name of the check or prompt that asked, for the call's span. `None` for `embed` and `transcribe`: neither is asked by a named check or prompt.
    /// A check's fallback is asked on the check's behalf, so its request names the check and not the fallback prompt (which the check fixes anyway).
    pub(crate) asked: Option<&'static str>,
    /// Which of a check's two askers this request is, for the call's span. `None` for every request that is not part of a `decide`.
    pub(crate) answerer: Option<Answerer>,
    /// Which ask of the call this paid request belongs to, for `CallEvent::AttemptPaid`. A request can take several attempts (the next model, one repair ask).
    pub(crate) request: usize,
}

/// The two askers of a `decide`: Jev first, and the check's fallback prompt when Jev was not asked or its pick did not stand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Answerer {
    Jev,
    Fallback,
}

impl Answerer {
    pub(crate) const fn word(self) -> &'static str {
        match self {
            Answerer::Jev => "jev",
            Answerer::Fallback => "fallback",
        }
    }
}

type Inside<R> = Result<MeteredReply<(R, Duration)>, MeteredFailure<(Ending, Duration)>>;

/// The timeout lives INSIDE the closure and never around `pay` (a drop of `pay` is not a cancel of the call), and
/// so does the stopwatch that feeds telemetry.
pub(crate) async fn attempt<R, F, Fut>(ctx: &Ctx<'_>, spec: Spec, send: F) -> Attempt<R>
where
    R: Priced + Send + 'static,
    F: FnOnce() -> Fut + Send + 'static,
    Fut: Future<Output = Result<R, RequestFailed>> + Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    let spend = ctx.spend.clone();
    let clock = ctx.client.inner().clock.clone();
    let caller_gone = Arc::clone(&ctx.gone.flag);
    let watch = ctx.watch.clone();
    let call_starts = ctx.client.call_starts().clone();
    // Made HERE, while the caller's poll is running, so it is a child of the caller's span. The task keeps its own handle to write the
    // outcome into; this one writes `lost` when the task died before it could.
    let call_span = span::call(&spec);
    let recorded = call_span.clone();
    let task = async move {
        let vendor = spec.vendor;
        let model = spec.model;
        let give_up = spec.give_up;
        let bound = give_up.duration();
        let cancel_spend = spend.clone();
        let paid = call_starts.pay(&spend, spec.hold, move || async move {
            let watch = clock.stopwatch();
            let outcome = race_cancel(cancel_spend.cancelled(), tokio::time::timeout(bound, send())).await;
            let inside: Inside<R> = match outcome {
                Race::Cancelled => {
                    // `send()` was dropped immediately (closing the HTTP/2 stream or TCP socket
                    // instead of hanging up to 120s). Because bytes may already have been flushed,
                    // `RequestFailed::cancelled()` settles `Unknown`, never `$0`.
                    tracing::info!(
                        name: "ai_client.cancelled_in_flight",
                        vendor = vendor.label(),
                        model = %model,
                        elapsed_ms = ms(watch.elapsed()),
                    );
                    let failed = RequestFailed::cancelled();
                    Err(MeteredFailure::new((failed.ending, watch.elapsed()), failed.cost))
                }
                Race::Finished(Ok(Ok(reply))) => {
                    let cost = reply.bill().call();
                    Ok(MeteredReply::new((reply, watch.elapsed()), cost))
                }
                // The vendor file that read the failure decided both what the verb does next and what budget
                // books: unknown unless that vendor quoted a sentence (design 2.4 item 12).
                Race::Finished(Ok(Err(failed))) => Err(MeteredFailure::new((failed.ending, watch.elapsed()), failed.cost)),
                // The only place `ai_client.give_up` is logged: the attempt's OWN time limit fired. A vendor's
                // connect timeout is a `NoReply` and is not a give-up.
                Race::Finished(Err(_)) => {
                    tracing::warn!(
                        name: "ai_client.give_up",
                        vendor = vendor.label(),
                        model = %model,
                        give_up_ms = ms(bound),
                        measured_by = give_up.source(),
                    );
                    let failed = RequestFailed::gave_up();
                    Err(MeteredFailure::new((failed.ending, watch.elapsed()), failed.cost))
                }
            };
            inside
        }).await;

        let abandoned = caller_gone.load(Ordering::Acquire);
        let made = match paid {
            Ok(billed) => {
                let (reply, elapsed) = billed.value.into_inner();
                report(&spec, &recorded, "replied", abandoned, elapsed, billed.paid_ref);
                // From THIS task and before `tx.send`: the row is booked and the caller may already be gone. An observer called from the caller's future would
                // never see it, and one called after the send would not have seen it yet when the caller's `.await` returns.
                watch.emit(&CallEvent::AttemptPaid { request: spec.request, model: spec.model, receipt: billed.paid_ref });
                // Only a figure the reply stated or that was worked out from its own tokens: an `unknown` cost has no number to give and is counted at its
                // hold, which the ledger's row under `paid_ref` shows.
                if let Some(micro) = reply.bill().micro_usd() {
                    recorded.record("cost_micro_usd", micro);
                }
                Attempt::Replied { reply, paid_ref: billed.paid_ref }
            }
            Err(PayError::Call { error, paid_ref }) => {
                let (ending, elapsed) = error.into_inner();
                let outcome = if matches!(ending, Ending::Cancelled) { "cancelled" } else { "failed" };
                report(&spec, &recorded, outcome, abandoned, elapsed, paid_ref);
                watch.emit(&CallEvent::AttemptPaid { request: spec.request, model: spec.model, receipt: paid_ref });
                Attempt::Failed { ending, paid_ref }
            }
            // No request was made, so no row and no `paid_ref`.
            Err(PayError::OutOfMoney(e)) => {
                recorded.record("outcome", "out_of_money");
                Attempt::Refused(Stop::OutOfMoney(e))
            }
            Err(PayError::Stopped(s)) => {
                recorded.record("outcome", "budget_stopped");
                Attempt::Refused(Stop::Stopped(s))
            }
        };
        // A caller that is already gone cannot be handed the reply; the event above carries the row's id.
        if tx.send(made).is_err() {
            tracing::debug!(name: "ai_client.attempt_unclaimed", model = %spec.model);
        }
    };
    // A spawned task starts with no span entered, so the call's span is handed to it HERE, and that span was made while the caller's
    // poll was running, which is what makes it the caller's child. Without it `budget.pay` and `ai_client.attempt` would each start a
    // trace of their own, and the caller's trace would be missing the longest waits it makes. The task holds the span until the call
    // is over, so a dropped caller's span stays open that long, and every span above it with it, up to the root of the trace: a span
    // is not closed until the spans inside it are.
    tokio::spawn(task.instrument(call_span.clone()));
    match rx.await {
        Ok(made) => made,
        Err(_) => {
            call_span.record("outcome", "lost");
            Attempt::Lost
        }
    }
}

enum Race<T> {
    Cancelled,
    Finished(T),
}

async fn race_cancel<F: Future>(cancel: impl Future<Output = ()>, fut: F) -> Race<F::Output> {
    let mut cancel = std::pin::pin!(cancel);
    let mut fut = std::pin::pin!(fut);
    std::future::poll_fn(|cx| {
        if cancel.as_mut().poll(cx).is_ready() {
            return std::task::Poll::Ready(Race::Cancelled);
        }
        match fut.as_mut().poll(cx) {
            std::task::Poll::Ready(out) => std::task::Poll::Ready(Race::Finished(out)),
            std::task::Poll::Pending => std::task::Poll::Pending,
        }
    })
    .await
}

fn ms(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Counts, durations and ids only; nothing from an input or a reply. The call's span gets the same outcome and receipt as the event, from
/// this one place, so the two cannot say different things about one attempt.
fn report(spec: &Spec, call_span: &tracing::Span, outcome: &'static str, abandoned: bool, elapsed: Duration, paid_ref: PaidRef) {
    call_span.record("outcome", outcome);
    call_span.record("paid_ref", tracing::field::display(paid_ref.uuid()));
    tracing::info!(
        name: "ai_client.attempt",
        operation = spec.operation,
        vendor = spec.vendor.label(),
        model = %spec.model,
        outcome,
        abandoned,
        milliseconds = ms(elapsed),
        paid_ref = %paid_ref.uuid(),
    );
}

impl Stop {
    pub(crate) fn into_reason(self) -> crate::answer::Reason {
        match self {
            Stop::OutOfMoney(e) => crate::answer::Reason::OutOfMoney(e),
            Stop::Stopped(s) => crate::answer::Reason::BudgetStopped(s),
        }
    }

    pub(crate) fn into_embed_reason(self) -> crate::answer::EmbedReason {
        match self {
            Stop::OutOfMoney(e) => crate::answer::EmbedReason::OutOfMoney(e),
            Stop::Stopped(s) => crate::answer::EmbedReason::BudgetStopped(s),
        }
    }

    pub(crate) fn into_transcribe_reason(self) -> crate::answer::TranscribeReason {
        match self {
            Stop::OutOfMoney(e) => crate::answer::TranscribeReason::OutOfMoney(e),
            Stop::Stopped(s) => crate::answer::TranscribeReason::BudgetStopped(s),
        }
    }
}
