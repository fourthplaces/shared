//! The guarded verb (design 7.2, 7.4). Jev's pick is used only inside this function, and only when the check's record
//! names this exact check and Jev's probability for the option it picked is strictly above the cut. No public value
//! carries a pick, a number or a pass.

use budget::{PaidRef, Spend};
use schemars::JsonSchema;
use serde::Serialize;
use serde_json::Value;

use crate::answer::{Answered, OurSide, Reason, Trouble, Unanswered};
use crate::attempt::{attempt, Answerer, Attempt, Ctx, Gone, Spec};
use crate::call::Watch;
use crate::check::{sorted_options, Check, ChoiceOption, Choices, Fallback, State};
use crate::client::AiClient;
use crate::counters::Claim;
use crate::json;
use crate::models::{Billing, FIXED_ANSWER, JEV_1_13};
use crate::money::{bytes, hold_for};
use crate::typesafe::{ENVELOPE_TOKENS, MAX_BODY_BYTES, MAX_STATE_BYTES};
use crate::vendor::{Ending, JevCall, RawPick};

pub(crate) async fn call_decide<I, C>(client: &AiClient, check: &Check<I, C>, input: &I, spend: &Spend, watch: &Watch) -> Result<Answered<C>, Unanswered>
where
    I: Serialize + JsonSchema + Sync + 'static,
    C: Choices,
{
    let mut gone = Gone::new();
    let ctx = Ctx { client, spend, gone: &gone, watch };
    let end = decide(&ctx, check, input).await;
    gone.finish();
    end
}

/// How a check that asks Jev is being used.
#[derive(Clone, Copy)]
enum Mode {
    /// A record names this check: a pick above `cut_ppm` is the answer.
    Measured { cut_ppm: u32 },
    /// No record yet: Jev's pick is only a sample, and the fallback answers every time.
    Measuring { max_calls: u32 },
    /// Any valid pick from Jev is the final answer. The fallback is asked only when Jev is unavailable.
    JevFirst,
}

/// A Jev pick that is one of our options and has a usable probability.
struct Picked<C> {
    value: C,
    key: &'static str,
    probability: f64,
    confidence: Option<f64>,
    /// Probabilities for our own options only: a closed set of keys, never vendor text.
    probabilities: Vec<(&'static str, f64)>,
    paid_ref: PaidRef,
}

enum Jev<C> {
    NotAsked,
    Asked { receipts: Vec<PaidRef>, pick: Option<Picked<C>> },
}

fn guard(check: &'static str, outcome: &'static str) {
    tracing::info!(name: "ai_client.guard", check, outcome);
}

async fn decide<I, C>(ctx: &Ctx<'_>, check: &Check<I, C>, input: &I) -> Result<Answered<C>, Unanswered>
where
    I: Serialize + JsonSchema + Sync + 'static,
    C: Choices,
{
    let inner = ctx.client.inner();

    // A check with no state never asks Jev, so it never needs its digest: hashing a schema on every free decide
    // would be speed spent on nothing, and speed is Jev's whole job.
    let plan: Option<(Mode, String)> = match check.state() {
        // JevFirst: Jev is always asked; any valid pick wins. No measurement or cut; keyed by check
        // digest so two checks sharing a name with different instructions or options never share a latch.
        State::JevFirst => Some((Mode::JevFirst, check.digest())),
        State::Unmeasured => None,
        State::Measured(record) if check.is_current() => {
            Some((Mode::Measured { cut_ppm: record.cut_ppm() }, record.check().to_owned()))
        }
        State::Measured(record) => {
            let digest = check.digest();
            // Counted on every call, logged once per process: a log per call is a flood at 1,000 calls a second.
            guard(check.name(), "stale");
            if inner.counters.first_stale(&digest) {
                tracing::error!(
                    name: "ai_client.stale_record",
                    check = check.name(),
                    evidence = record.evidence(),
                );
            }
            None
        }
        State::Measuring { until, max_calls } => {
            // ISO dates compare as text, so there is no parse: a mistyped date still stops at the call count.
            let today = inner.clock.now().format("%Y-%m-%d").to_string();
            if today.as_str() > until {
                guard(check.name(), "ended");
                None
            } else {
                Some((Mode::Measuring { max_calls }, check.digest()))
            }
        }
    };

    let mode = plan.as_ref().map(|(mode, _)| *mode);
    let jev = match &plan {
        Some((mode, digest)) => ask_jev(ctx, check, input, digest, *mode).await?,
        None => Jev::NotAsked,
    };

    let mut receipts = Vec::new();
    if let Jev::Asked { receipts: paid, pick } = jev {
        receipts = paid;
        if let Some(picked) = pick {
            match mode {
                Some(Mode::Measured { cut_ppm }) => {
                    // `confidence` is the gap between Jev's top two options and is never compared: only the
                    // probability of the option it picked is (rev 9.1).
                    let above = picked.probability > f64::from(cut_ppm) / 1_000_000.0;
                    let safe = matches!(check.fallback(), Fallback::Answer(answer) if answer.key() == picked.key);
                    if safe {
                        // Jev choosing the safe option, at any probability, is the fixed answer: Jev's word is
                        // only ever used to move AWAY from the safe thing.
                        guard(check.name(), "safe");
                    } else if above {
                        guard(check.name(), "passed");
                        return Ok(Answered::new(picked.value, JEV_1_13, receipts));
                    } else {
                        guard(check.name(), "below_cut");
                    }
                }
                Some(Mode::Measuring { .. }) => {
                    guard(check.name(), "measuring");
                    sample(check.name(), &picked);
                }
                Some(Mode::JevFirst) => {
                    guard(check.name(), "passed");
                    return Ok(Answered::new(picked.value, JEV_1_13, receipts));
                }
                None => {}
            }
        }
    }

    match check.fallback() {
        Fallback::Prompt(prompt) => {
            // JevFirst: restrict the fallback to its first model and skip repair on a bad reply.
            let asker = match mode {
                Some(Mode::JevFirst) => json::Asker::SingleFallbackOf(check.name()),
                _ => json::Asker::FallbackOf(check.name()),
            };
            match json::run_fallback(ctx.client, prompt, input, ctx.spend, asker, ctx.watch, 2).await {
                Ok(mut answered) => {
                    receipts.extend(answered.receipts);
                    answered.receipts = receipts;
                    Ok(answered)
                }
                Err(mut unanswered) => {
                    receipts.extend(unanswered.receipts);
                    unanswered.receipts = receipts;
                    Err(unanswered)
                }
            }
        }
        // No request, no row, and so not a money stop even on an exhausted `Spend`.
        Fallback::Answer(answer) => Ok(Answered::new(*answer, FIXED_ANSWER, receipts)),
    }
}

/// The only emission of raw numbers, and only for a check still `.measuring` (design 2.2 item 5). The scoring tool
/// joins `paid_ref` to the caller's filed receipts, so the input stays in the caller's store.
fn sample<C>(check: &'static str, picked: &Picked<C>) {
    let probabilities = picked.probabilities.iter().map(|(k, p)| format!("{k}={p}")).collect::<Vec<_>>().join(",");
    tracing::info!(
        name: "ai_client.sample",
        check,
        pick_key = picked.key,
        confidence = ?picked.confidence,
        probabilities = %probabilities,
        paid_ref = %picked.paid_ref.uuid(),
    );
}

/// Asks Jev when every free check allows it. `Err` is an ending (money, or an account problem on a measured check);
/// everything else is the fallback's turn.
async fn ask_jev<I, C>(ctx: &Ctx<'_>, check: &Check<I, C>, input: &I, digest: &str, mode: Mode) -> Result<Jev<C>, Unanswered>
where
    I: Serialize + JsonSchema + Sync + 'static,
    C: Choices,
{
    let inner = ctx.client.inner();
    let none_paid = Vec::new;

    let Ok(state) = serde_json::to_value(input) else {
        return Err(Unanswered::new(Reason::OnOurSide(OurSide::INPUT_CANNOT_BE_WRITTEN), none_paid()));
    };
    let options = sorted_options::<C>();
    let question_bytes: usize =
        check.instructions().len() + options.iter().map(|o| o.key().len() + o.criterion().len()).sum::<usize>();
    if state.to_string().len() + question_bytes > MAX_STATE_BYTES {
        return Ok(Jev::NotAsked);
    }
    let call = JevCall { state, instructions: check.instructions(), options };

    // A key that cannot be sent, or a shut window, is an account problem found before any request: free.
    let blocked = match inner.decider.ready() {
        Err(why) => Some(why),
        Ok(()) if inner.windows.typesafe.is_shut() => Some(OurSide::WINDOW_SHUT),
        Ok(()) => None,
    };
    if let Some(why) = blocked {
        return refused(ctx, check, mode, digest, Refusal { why, shut: false, sent: false }, none_paid());
    }

    let body = match inner.decider.encode(&call) {
        Ok(bytes) => bytes,
        Err(why) => return Err(Unanswered::new(Reason::OnOurSide(why), none_paid())),
    };
    if body.len() > MAX_BODY_BYTES {
        return Ok(Jev::NotAsked);
    }

    let _probe_guard = match mode {
        Mode::Measuring { max_calls } => {
            // Counted only now, when the request will actually go: a call that never sends books nothing and is not
            // counted (rosetta.contract.md:251-259).
            match inner.counters.claim(digest, max_calls) {
                Claim::Granted => None,
                Claim::Spent => {
                    guard(check.name(), "ended");
                    return Ok(Jev::NotAsked);
                }
                Claim::Latched => {
                    tracing::error!(name: "ai_client.account", vendor = "typesafe", check = check.name(), why = "latched off Jev");
                    guard(check.name(), "jev_refused");
                    return Ok(Jev::NotAsked);
                }
            }
        }
        Mode::JevFirst => match inner.counters.jev_gate(digest) {
            crate::counters::JevGate::Skip => {
                guard(check.name(), "jev_refused");
                return Ok(Jev::NotAsked);
            }
            crate::counters::JevGate::Proceed(probe) => probe,
        },
        Mode::Measured { .. } => None,
    };

    let Billing::Metered(rates) = JEV_1_13.billing() else {
        return Err(Unanswered::new(Reason::OnOurSide(OurSide::NO_RATES), none_paid()));
    };
    let Ok(hold) = hold_for(*rates, bytes(body.len()) + ENVELOPE_TOKENS, 0) else {
        return Err(Unanswered::new(Reason::OnOurSide(OurSide::HOLD_UNSIZED), none_paid()));
    };

    let decider = std::sync::Arc::clone(&inner.decider);
    let asked = check.name();
    ctx.watch.started(1);
    let made = attempt(ctx, Spec { vendor: JEV_1_13.vendor(), model: JEV_1_13, give_up: JEV_1_13.give_up(), hold, operation: "decide", asked: Some(asked), answerer: Some(Answerer::Jev), request: 1 }, move || async move {
        decider.send(asked, body).await
    })
    .await;

    match made {
        Attempt::Refused(stop) => {
            ctx.watch.failed(1, Trouble::Money);
            Err(Unanswered::new(stop.into_reason(), none_paid()))
        }
        Attempt::Lost => {
            ctx.watch.failed(1, Trouble::OurSetup);
            Err(Unanswered::new(Reason::OnOurSide(OurSide::ATTEMPT_LOST), none_paid()))
        }
        Attempt::Failed { ending, paid_ref } => match ending {
            // The world, or an input over Jev's own limit: the fallback answers.
            Ending::World | Ending::Unreadable => {
                ctx.watch.failed(1, Trouble::TheModel);
                Ok(Jev::Asked { receipts: vec![paid_ref], pick: None })
            }
            Ending::TooBig => {
                ctx.watch.failed(1, Trouble::OurLimit);
                Ok(Jev::Asked { receipts: vec![paid_ref], pick: None })
            }
            Ending::Ours { why, shut } => {
                ctx.watch.failed(1, Trouble::OurSetup);
                refused(ctx, check, mode, digest, Refusal { why, shut, sent: true }, vec![paid_ref])
            }
            Ending::Cancelled => {
                ctx.watch.failed(1, Trouble::Money);
                Err(Unanswered::new(Reason::BudgetStopped(budget::Stopped::Cancelled), vec![paid_ref]))
            }
        },
        Attempt::Replied { reply, paid_ref } => {
            if reply.served_as.as_deref().is_some_and(|served| !JEV_1_13.reported_as(served)) {
                ctx.watch.failed(1, Trouble::OurSetup);
                let refusal = Refusal { why: OurSide::SERVED_ANOTHER_MODEL, shut: false, sent: true };
                return refused(ctx, check, mode, digest, refusal, vec![paid_ref]);
            }
            if matches!(mode, Mode::JevFirst) {
                inner.counters.clear_cooldown(digest);
            }
            ctx.watch.answered(1, JEV_1_13);
            let options = &call.options;
            let pick = reply.pick.and_then(|raw| validate(raw, options, paid_ref));
            Ok(Jev::Asked { receipts: vec![paid_ref], pick })
        }
    }
}

/// An account problem, and whether a request was made for it. Only a request that came back refused latches a check:
/// one skipped for a shut window or a key that cannot be sent cost nothing and ends with the window.
struct Refusal {
    why: OurSide,
    shut: bool,
    sent: bool,
}

/// An account problem: something WE own is wrong, so another model would not fix it and a paid fall-through would
/// only hide it. A measured check ends the call. A check still `.measuring` was never going to use Jev's answer, so
/// its fallback was always the answer: Jev is skipped, and, because several of these endings shut no window and
/// would otherwise be paid for again on every call, the check is latched off Jev for the process.
fn refused<I, C>(
    ctx: &Ctx<'_>,
    check: &Check<I, C>,
    mode: Mode,
    digest: &str,
    refusal: Refusal,
    receipts: Vec<PaidRef>,
) -> Result<Jev<C>, Unanswered>
where
    I: 'static,
    C: Choices,
{
    let Refusal { why, shut, sent } = refusal;
    let inner = ctx.client.inner();
    if shut {
        inner.windows.typesafe.shut(&inner.clock);
    }
    tracing::error!(name: "ai_client.account", vendor = "typesafe", check = check.name(), why = why.words());
    match mode {
        Mode::Measured { .. } => Err(Unanswered::new(Reason::OnOurSide(why), receipts)),
        Mode::Measuring { .. } => {
            if sent {
                inner.counters.latch(digest);
            }
            guard(check.name(), "jev_refused");
            Ok(Jev::Asked { receipts, pick: None })
        }
        // Jev is unavailable; the fallback prompt answers. Cool this check down off Jev for
        // `COOLDOWN_FOR` (half-open) on per-check refusals that shut no vendor window, so a
        // single malformed input cannot permanently disable Jev for the process lifetime.
        Mode::JevFirst => {
            if sent && !shut && inner.counters.cool_down(digest, &inner.clock) {
                tracing::error!(
                    name: "ai_client.account",
                    vendor = "typesafe",
                    check = check.name(),
                    why = why.words(),
                    "cooling check down off Jev (half-open)"
                );
            }
            guard(check.name(), "jev_refused");
            Ok(Jev::Asked { receipts, pick: None })
        }
    }
}

/// A choice that is not one of our options, a probability that is missing, outside 0..=1 or not a number: the
/// reply is unusable and the fallback answers. Only the picked option's probability is read.
fn validate<C: Choices>(raw: RawPick, options: &[ChoiceOption], paid_ref: PaidRef) -> Option<Picked<C>> {
    let option = options.iter().find(|o| o.key() == raw.choice)?;
    let probability = raw.probabilities.iter().find(|(key, _)| *key == raw.choice).map(|(_, p)| *p)?;
    if !probability.is_finite() || !(0.0..=1.0).contains(&probability) {
        return None;
    }
    let Ok(value) = serde_json::from_value::<C>(Value::String(option.key().to_owned())) else {
        return None;
    };
    let probabilities = options
        .iter()
        .filter_map(|o| raw.probabilities.iter().find(|(key, _)| key == o.key()).map(|(_, p)| (o.key(), *p)))
        .collect();
    Some(Picked { value, key: option.key(), probability, confidence: raw.confidence, probabilities, paid_ref })
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, reason = "unit tests assert by panicking")]
    use std::collections::VecDeque;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    use async_trait::async_trait;
    use budget::fakes::FakeLedger;
    use clock::{Clock, Time};
    use serde::Serialize;

    use crate::fakes::{Reply, Script};
    use crate::models::{JEV_1_13, LUNA};
    use crate::money::Bill;
    use crate::prompt::Prompt;
    use crate::typesafe::{self, Fault};
    use crate::vendor::{Decider, JevCall, JevReply, RawPick, RequestFailed};
    use crate::{AiClient, Check, Choices};

    #[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Choices)]
    #[serde(rename_all = "snake_case")]
    enum YesNo {
        Yes,
        No,
    }

    static FALLBACK: Prompt<String, YesNo> = Prompt::new("jev-latch-fallback", "Answer.", &[LUNA], 64);
    static JEV_CHECK_422: Check<String, YesNo> = Check::jev_first("jev-latch-422", "Decide.", &FALLBACK);
    static JEV_CHECK_413: Check<String, YesNo> = Check::jev_first("jev-latch-413", "Decide.", &FALLBACK);
    static JEV_CHECK_429: Check<String, YesNo> = Check::jev_first("jev-latch-429", "Decide.", &FALLBACK);

    struct QueueDecider {
        calls: Arc<AtomicUsize>,
        replies: Mutex<VecDeque<Result<JevReply, RequestFailed>>>,
    }

    #[async_trait]
    impl Decider for QueueDecider {
        fn ready(&self) -> Result<(), crate::answer::OurSide> {
            Ok(())
        }

        fn encode(&self, call: &JevCall) -> Result<Vec<u8>, crate::answer::OurSide> {
            typesafe::encode(call)
        }

        async fn send(&self, _check: &'static str, _body: Vec<u8>) -> Result<JevReply, RequestFailed> {
            self.calls.fetch_add(1, Ordering::SeqCst);
            self.replies
                .lock()
                .expect("queue lock")
                .pop_front()
                .expect("unexpected extra Jev send")
        }
    }

    fn client_with_decider(
        fallback_replies: Vec<Reply>,
        jev_replies: Vec<Result<JevReply, RequestFailed>>,
    ) -> (AiClient, Arc<AtomicUsize>, clock::ClockControl) {
        let (clock, handle) = Clock::manual(Time::UNIX_EPOCH);
        let base = AiClient::scripted(Script::new().on(&FALLBACK, fallback_replies), clock.clone());
        let calls = Arc::new(AtomicUsize::new(0));
        let decider: Arc<dyn Decider> = Arc::new(QueueDecider {
            calls: Arc::clone(&calls),
            replies: Mutex::new(VecDeque::from(jev_replies)),
        });
        let inner = base.inner();
        let ai = AiClient::from_vendors(
            Arc::clone(&inner.writer),
            Arc::clone(&inner.embedder),
            decider,
            Arc::clone(&inner.hearer),
            clock,
        );
        (ai, calls, handle)
    }

    #[tokio::test]
    async fn jev_first_cools_down_on_422_and_recovers_after_cooldown() {
        let ok_pick = || JevReply {
            served_as: Some(JEV_1_13.slug().to_owned()),
            pick: Some(RawPick {
                choice: "no".to_owned(),
                probabilities: vec![("yes".to_owned(), 0.1), ("no".to_owned(), 0.9)],
                confidence: Some(0.8),
            }),
            cost: Bill::unknown(),
        };
        let (ai, jev_calls, clock) = client_with_decider(
            vec![Reply::answer(YesNo::Yes), Reply::answer(YesNo::Yes)],
            vec![
                Err(typesafe::failed(Fault::Status { code: 422, error_type: None })),
                Ok(ok_pick()),
                Ok(ok_pick()),
            ],
        );
        let spend = FakeLedger::open().paying();

        let first = ai.decide(&JEV_CHECK_422, &"first".to_owned(), &spend).await.expect("first call falls back");
        assert_eq!(first.answer, YesNo::Yes);
        assert_eq!(first.receipts.len(), 2, "first call paid Jev (422) and then fallback");
        assert_eq!(jev_calls.load(Ordering::SeqCst), 1);

        let second = ai.decide(&JEV_CHECK_422, &"second".to_owned(), &spend).await.expect("second call skips cooling-down Jev");
        assert_eq!(second.answer, YesNo::Yes);
        assert_eq!(second.receipts.len(), 1, "cooling-down Jev must not be called or billed again");
        assert_eq!(jev_calls.load(Ordering::SeqCst), 1);

        // After COOLDOWN_FOR (300 s), Jev is probed half-open and recovers permanently on success.
        clock.advance(std::time::Duration::from_secs(301));
        let third = ai.decide(&JEV_CHECK_422, &"third".to_owned(), &spend).await.expect("half-open probe recovers Jev");
        assert_eq!(third.answer, YesNo::No);
        assert_eq!(third.answered_by, JEV_1_13);
        assert_eq!(third.receipts.len(), 1);
        assert_eq!(jev_calls.load(Ordering::SeqCst), 2);

        let fourth = ai.decide(&JEV_CHECK_422, &"fourth".to_owned(), &spend).await.expect("recovered Jev stays active");
        assert_eq!(fourth.answer, YesNo::No);
        assert_eq!(fourth.answered_by, JEV_1_13);
        assert_eq!(jev_calls.load(Ordering::SeqCst), 3);
    }

    #[tokio::test]
    async fn jev_first_http_413_falls_back_without_latching_smaller_inputs() {
        assert_eq!(
            typesafe::failed(Fault::Status { code: 413, error_type: None }).ending,
            crate::vendor::Ending::TooBig,
            "HTTP 413 must classify as TooBig (not World or Ours)"
        );
        let ok_pick = JevReply {
            served_as: Some(JEV_1_13.slug().to_owned()),
            pick: Some(RawPick {
                choice: "no".to_owned(),
                probabilities: vec![("yes".to_owned(), 0.1), ("no".to_owned(), 0.9)],
                confidence: Some(0.8),
            }),
            cost: Bill::unknown(),
        };
        let (ai, jev_calls, _clock) = client_with_decider(
            vec![Reply::answer(YesNo::Yes)],
            vec![
                Err(typesafe::failed(Fault::Status { code: 413, error_type: None })),
                Ok(ok_pick),
            ],
        );
        let spend = FakeLedger::open().paying();

        let first = ai.decide(&JEV_CHECK_413, &"too-large".to_owned(), &spend).await.expect("413 falls back");
        assert_eq!(first.answer, YesNo::Yes);
        assert_eq!(first.receipts.len(), 2);
        assert_eq!(jev_calls.load(Ordering::SeqCst), 1);

        let second = ai.decide(&JEV_CHECK_413, &"small".to_owned(), &spend).await.expect("413 must not latch Jev");
        assert_eq!(second.answer, YesNo::No);
        assert_eq!(second.answered_by, JEV_1_13);
        assert_eq!(second.receipts.len(), 1);
        assert_eq!(jev_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn jev_first_unrecognised_429_shuts_window_without_permanently_latching() {
        let ok_pick = JevReply {
            served_as: Some(JEV_1_13.slug().to_owned()),
            pick: Some(RawPick {
                choice: "no".to_owned(),
                probabilities: vec![("yes".to_owned(), 0.1), ("no".to_owned(), 0.9)],
                confidence: Some(0.8),
            }),
            cost: Bill::unknown(),
        };
        let (ai, jev_calls, clock) = client_with_decider(
            vec![Reply::answer(YesNo::Yes), Reply::answer(YesNo::Yes)],
            vec![
                Err(typesafe::failed(Fault::Status { code: 429, error_type: None })),
                Ok(ok_pick),
            ],
        );
        let spend = FakeLedger::open().paying();

        let first = ai.decide(&JEV_CHECK_429, &"first".to_owned(), &spend).await.expect("429 falls back");
        assert_eq!(first.answer, YesNo::Yes);
        assert_eq!(first.receipts.len(), 2, "first call paid Jev (429) and then fallback");
        assert_eq!(jev_calls.load(Ordering::SeqCst), 1);

        let second = ai.decide(&JEV_CHECK_429, &"during-window".to_owned(), &spend).await.expect("shut window skips Jev");
        assert_eq!(second.answer, YesNo::Yes);
        assert_eq!(second.receipts.len(), 1, "shut window must avoid double-paying Jev");
        assert_eq!(jev_calls.load(Ordering::SeqCst), 1);

        clock.advance(std::time::Duration::from_secs(301));
        let third = ai.decide(&JEV_CHECK_429, &"after-window".to_owned(), &spend).await.expect("Jev resumes after SHUT_FOR");
        assert_eq!(third.answer, YesNo::No);
        assert_eq!(third.answered_by, JEV_1_13);
        assert_eq!(third.receipts.len(), 1);
        assert_eq!(jev_calls.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn jev_first_half_open_probe_413_does_not_rearm_300s_cooldown() {
        static JEV_CHECK_PROBE: Check<String, YesNo> = Check::jev_first("jev-probe-test", "yes or no", &FALLBACK);
        let ok_pick = JevReply {
            served_as: Some(JEV_1_13.slug().to_owned()),
            pick: Some(RawPick {
                choice: "no".to_owned(),
                probabilities: vec![("yes".to_owned(), 0.1), ("no".to_owned(), 0.9)],
                confidence: Some(0.8),
            }),
            cost: Bill::unknown(),
        };
        let (ai, jev_calls, clock) = client_with_decider(
            vec![Reply::answer(YesNo::Yes), Reply::answer(YesNo::Yes), Reply::answer(YesNo::Yes)],
            vec![
                Err(typesafe::failed(Fault::Status { code: 422, error_type: None })),
                Err(typesafe::failed(Fault::Status { code: 413, error_type: None })),
                Ok(ok_pick),
            ],
        );
        let spend = FakeLedger::open().paying();

        // 1. 422 enters 300s cooldown.
        let r1 = ai.decide(&JEV_CHECK_PROBE, &"bad".to_owned(), &spend).await.expect("422 falls back");
        assert_eq!(r1.answer, YesNo::Yes);
        assert_eq!(jev_calls.load(Ordering::SeqCst), 1);

        // 2. While cooling down, Jev is skipped.
        let r2 = ai.decide(&JEV_CHECK_PROBE, &"during".to_owned(), &spend).await.expect("skipped during cooldown");
        assert_eq!(r2.answer, YesNo::Yes);
        assert_eq!(jev_calls.load(Ordering::SeqCst), 1);

        // 3. After 301s, probe runs and hits 413 (TooBig) — must NOT re-arm a fresh 300s cooldown!
        clock.advance(std::time::Duration::from_secs(301));
        let r3 = ai.decide(&JEV_CHECK_PROBE, &"too-big-probe".to_owned(), &spend).await.expect("413 falls back");
        assert_eq!(r3.answer, YesNo::Yes);
        assert_eq!(jev_calls.load(Ordering::SeqCst), 2);

        // 4. Very next call (0s later!) immediately probes Jev and succeeds.
        let r4 = ai.decide(&JEV_CHECK_PROBE, &"good".to_owned(), &spend).await.expect("immediate recovery");
        assert_eq!(r4.answer, YesNo::No);
        assert_eq!(r4.answered_by, JEV_1_13);
        assert_eq!(jev_calls.load(Ordering::SeqCst), 3);
    }
}
