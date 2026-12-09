//! The approved reservation contract runs through the real encoder and budget, with only transport scripted.
#![allow(clippy::expect_used, reason = "contract assertions fail loudly")]

use std::num::NonZeroUsize;
use ai_client::{AiClient, ChatOptions, ChatReason, History, Model, Picture, Prompt, QuoteRefused, Reason, HAIKU_5_5, LUNA, MERCURY_2_5, SONNET_5_5};
use ai_client::fakes::{InMemoryHistory, Reply, Script};
use budget::{fakes::FakeLedger, Usd};
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

#[derive(Serialize, JsonSchema)]
struct Input { text: String }
#[derive(Debug, Deserialize, JsonSchema)]
struct Answer { value: String }

fn prompt(models: &'static [Model]) -> Prompt<Input, Answer> {
    Prompt::new("request-bound", "Read the supplied text as JSON.", models, 1_000)
}
fn bound(n: usize) -> NonZeroUsize { NonZeroUsize::new(n).expect("nonzero bound") }
fn clock() -> Clock { Clock::manual(Time::UNIX_EPOCH).0 }
fn body_len(body: &Value) -> usize { serde_json::to_vec(body).expect("encoded body").len() }
fn held(ledger: &FakeLedger) -> Usd {
    ledger.reservations().iter().fold(Usd::ZERO, |sum, row| sum.checked_add(row.held).expect("test sum"))
}

#[tokio::test]
async fn exact_encoded_boundary_includes_schema_wrappers_escaping_and_multilingual_text() {
    for text in ["plain", "\"\\\n\t<text>\u{0001}", "岩茶と台湾のお茶 🍵"] {
        let input = Input { text: text.repeat(200) };
        let unbounded = prompt(&[LUNA]);
        assert_eq!(unbounded.maximum_reservation(), Err(QuoteRefused::Unbounded));
        let (script, recorded) = Script::new().on(&unbounded, [Reply::Declined]).recording();
        let ledger = FakeLedger::open();
        assert!(AiClient::scripted(script, clock()).json(&unbounded, &input, &ledger.paying()).await.is_err());
        let bodies = recorded.bodies();
        let [body] = bodies.as_slice() else { panic!("one native body") };
        let bytes = body_len(body);
        for (limit, sent) in [(bytes, true), (bytes - 1, false)] {
            let job = prompt(&[LUNA]).with_request_byte_limit(bound(limit));
            assert_eq!(job.digest(), unbounded.digest());
            let (script, recorded) = Script::new().on(&job, [Reply::Declined]).recording();
            let ledger = FakeLedger::open();
            let result = AiClient::scripted(script, clock()).json(&job, &input, &ledger.paying()).await;
            let error = result.expect_err("decline or byte refusal");
            assert_eq!(recorded.bodies().len(), usize::from(sent));
            assert_eq!(ledger.reservations().len(), usize::from(sent));
            assert_eq!(error.receipts.len(), usize::from(sent));
            if !sent { assert!(matches!(error.reason, Reason::InputTooBig)); }
            assert!(held(&ledger) <= job.maximum_reservation().expect("bounded quote"));
        }
    }
}

/// `room_left` builds nothing of its own: under a limit it is the sent first request of the listed model whose request is biggest.
#[tokio::test]
async fn room_left_under_a_limit_is_the_sent_first_request_of_the_biggest_listed_model() {
    for text in ["plain", "\"\\\n\t\u{0001}", "<p></p><_x a=1>", "岩茶と台湾のお茶 🍵"] {
        let input = Input { text: text.repeat(200) };
        let mut sent_bytes = Vec::new();
        for models in [&[MERCURY_2_5][..], &[HAIKU_5_5][..]] {
            let job = prompt(models);
            let (script, recorded) = Script::new().on(&job, [Reply::Declined]).recording();
            let _declined = AiClient::scripted(script, clock()).json(&job, &input, &FakeLedger::open().paying()).await;
            sent_bytes.push(body_len(recorded.bodies().first().expect("one sent body")));
        }
        // Haiku is listed second and its request is the longer one, so a count of the first model alone would be short.
        let [mercury, haiku] = sent_bytes.as_slice() else { panic!("two models, two sizes") };
        assert!(haiku > mercury);
        for (limit, room, sent) in [(haiku + 1, 1, 2), (*haiku, 0, 2), (haiku - 1, 0, 1)] {
            let job = prompt(&[MERCURY_2_5, HAIKU_5_5]).with_request_byte_limit(bound(limit));
            assert_eq!(job.room_left(&input), room, "{text:?} under {limit}");
            let (script, recorded) = Script::new().on(&job, [Reply::Declined, Reply::Declined]).recording();
            let error = AiClient::scripted(script, clock()).json(&job, &input, &FakeLedger::open().paying()).await.expect_err("declined or refused");
            assert_eq!(recorded.bodies().len(), sent, "{text:?} under {limit}");
            assert_eq!(matches!(error.reason, Reason::InputTooBig), sent == 1);
        }
        // A limit nothing reaches leaves the input ceiling's own answer, which is also the answer with no limit.
        let unbounded = prompt(&[MERCURY_2_5, HAIKU_5_5]);
        assert_eq!(prompt(&[MERCURY_2_5, HAIKU_5_5]).with_request_byte_limit(NonZeroUsize::MAX).room_left(&input), unbounded.room_left(&input));
    }
    // An input with nothing in it that is over the limit by itself is not said to fit.
    assert_eq!(prompt(&[LUNA]).with_request_byte_limit(NonZeroUsize::MIN).room_left(&Input { text: String::new() }), 0);
}

#[tokio::test]
async fn an_oversized_repair_stops_before_its_hold_or_any_fallback_and_keeps_the_first_receipt() {
    let input = Input { text: "a source".into() };
    let job = prompt(&[LUNA, SONNET_5_5]);
    let (script, recorded) = Script::new().on(&job, [Reply::Garbled, Reply::answer(json!({"value":"fixed"}))]).recording();
    let result = AiClient::scripted(script, clock()).json(&job, &input, &FakeLedger::open().paying()).await.expect("native repair");
    assert_eq!(result.answer.value, "fixed");
    let bodies = recorded.bodies();
    let [first, repair] = bodies.as_slice() else { panic!("first and repair") };
    assert!(body_len(repair) > body_len(first));
    for (limit, succeeds) in [(body_len(first), false), (body_len(repair), true)] {
        let job = prompt(&[LUNA, SONNET_5_5]).with_request_byte_limit(bound(limit));
        let (script, recorded) = Script::new().on(&job, [Reply::Garbled, Reply::answer(json!({"value":"fixed"}))]).recording();
        let ledger = FakeLedger::open();
        let result = AiClient::scripted(script, clock()).json(&job, &input, &ledger.paying()).await;
        if succeeds {
            assert_eq!(result.expect("exact repair boundary").receipts.len(), 2);
        } else {
            let error = result.expect_err("repair must not fit");
            assert!(matches!(error.reason, Reason::InputTooBig));
            assert_eq!(error.receipts.len(), 1);
        }
        assert_eq!(recorded.bodies().len(), if succeeds { 2 } else { 1 });
        assert!(held(&ledger) <= job.maximum_reservation().expect("quote"));
    }
}

#[tokio::test]
async fn the_quote_covers_all_models_and_repairs_not_just_the_successful_bill() {
    let job = prompt(&[LUNA, SONNET_5_5]).with_request_byte_limit(bound(10_000));
    let (script, recorded) = Script::new().on(&job, [Reply::Garbled, Reply::Garbled, Reply::Garbled, Reply::answer(json!({"value":"last"}))]).recording();
    let ledger = FakeLedger::open();
    let result = AiClient::scripted(script, clock()).json(&job, &Input { text: "sources".into() }, &ledger.paying()).await.expect("last attempt");
    assert_eq!(result.receipts.len(), 4);
    assert_eq!(recorded.bodies().len(), 4);
    assert_eq!(ledger.reservations().len(), 4);
    assert!(held(&ledger) <= job.maximum_reservation().expect("quote"));
    assert!(prompt(&[LUNA]).with_request_byte_limit(bound(10_000)).maximum_reservation().expect("Luna") < job.maximum_reservation().expect("both models"));
}

#[tokio::test]
async fn picture_reservations_include_the_declared_page_allowance_and_repair() {
    let job: Prompt<Picture, Answer> = Prompt::new("bounded-picture", "Read this page.", &[LUNA], 1_000).with_request_byte_limit(bound(4_000));
    let ledger = FakeLedger::open();
    let ai = AiClient::scripted(Script::new().on(&job, [Reply::Garbled, Reply::answer(json!({"value":"page"}))]), clock());
    let result = ai.json(&job, &Picture::pdf_page(bytes::Bytes::from_static(b"one page")), &ledger.paying()).await.expect("picture repair");
    assert_eq!(result.receipts.len(), 2);
    assert!(held(&ledger) <= job.maximum_reservation().expect("picture quote"));
    let text_only: Prompt<Input, Answer> = Prompt::new("bounded-picture", "Read this page.", &[LUNA], 1_000).with_request_byte_limit(bound(4_000));
    assert!(held(&ledger) > text_only.maximum_reservation().expect("text quote misses picture allowance"));
}

#[tokio::test]
async fn composing_with_chat_cannot_bypass_either_body_limit() {
    for (prompt_limit, history_limit) in [(1, 10_000), (10_000, 100)] {
        let job = prompt(&[LUNA]).with_request_byte_limit(bound(prompt_limit)).with_chat(ChatOptions { max_requests: 2, largest_history: history_limit });
        let history = InMemoryHistory::new();
        history.append(0, &job.opening(&Input { text: "hi".into() }).expect("opening fits")).await.expect("saved opening");
        let (script, recorded) = Script::new().on(&job, [Reply::Declined]).recording();
        let ledger = FakeLedger::open();
        let result = AiClient::scripted(script, clock()).chat(&job, &history, &ledger.paying()).await.expect_err("body exceeds one bound");
        assert!(matches!(result.reason, ChatReason::Asking(Reason::InputTooBig)));
        assert!(recorded.bodies().is_empty());
        assert!(ledger.reservations().is_empty());
    }
}

#[tokio::test]
async fn a_decision_fallback_obeys_its_prompts_bound() {
    #[derive(Debug, Copy, Clone, ai_client::Choices)]
    enum Pick { Yes, No }
    static FALLBACK: Prompt<Input, Pick> = Prompt::new("bounded-fallback", "Choose.", &[LUNA], 100).with_request_byte_limit(NonZeroUsize::MIN);
    let check = ai_client::Check::otherwise("choice", "Choose.", &FALLBACK);
    let (script, recorded) = Script::new().on(&FALLBACK, [Reply::Declined]).recording();
    let ledger = FakeLedger::open();
    let error = AiClient::scripted(script, clock()).decide(&check, &Input { text: "source".into() }, &ledger.paying()).await.expect_err("unmeasured check must use bounded fallback");
    assert!(matches!(error.reason, Reason::InputTooBig));
    assert!(error.receipts.is_empty());
    assert!(recorded.bodies().is_empty());
    assert!(ledger.reservations().is_empty());
}

/// Earned by receipt a3faa4b8-ad83-4f96-9f52-a6d3bf69b063: a $0.030595
/// hold followed by a $0.070101 bill. Prices are the endpoint catalog's upper
/// envelope on 2026-11-04, including regional and priority routes, not a bill estimate.
#[tokio::test]
async fn reservations_cover_published_prices_at_each_input_price_boundary() {
    for (models, boundary, before, after) in [
        (&[HAIKU_5_5][..], 100_000usize, (110_000u64, 550_000u64), (550_000u64, 2_750_000u64)),
        (&[LUNA][..], 272_000usize, (200_000, 1_000_000), (400_000, 1_500_000)),
        (&[MERCURY_2_5][..], 100_000usize, (40_000, 150_000), (40_000, 150_000)),
    ] {
        let job = prompt(models);
        let (script, recorded) = Script::new().on(&job, [Reply::Declined]).recording();
        let _declined = AiClient::scripted(script, clock()).json(&job, &Input { text: String::new() }, &FakeLedger::open().paying()).await;
        let frame = body_len(recorded.bodies().first().expect("encoded frame"));
        for bytes in [boundary - 1, boundary, boundary + 1] {
            let job = prompt(models).with_request_byte_limit(bound(bytes));
            let (script, recorded) = Script::new().on(&job, [Reply::Declined]).recording();
            let ledger = FakeLedger::open();
            let _declined = AiClient::scripted(script, clock()).json(&job, &Input { text: "x".repeat(bytes - frame) }, &ledger.paying()).await;
            assert_eq!(body_len(recorded.bodies().first().expect("sent at exact limit")), bytes);
            let (input_rate, output_rate) = if bytes < boundary { before } else { after };
            let expected = (bytes as u64 * input_rate).div_ceil(1_000_000) + (1_000 * output_rate).div_ceil(1_000_000);
            assert_eq!(held(&ledger).micro_usd(), expected, "{:?} at {bytes} encoded bytes", models);
            assert_eq!(job.maximum_reservation().expect("quote").micro_usd(), expected * 2);
            let chat = job.with_chat(ChatOptions { max_requests: 3, largest_history: bytes });
            assert_eq!(chat.max_cost().micro_usd(), expected * 6);
        }
    }
}

#[tokio::test]
async fn a_long_request_is_refused_before_transport_when_only_the_old_hold_fits() {
    let job = prompt(&[HAIKU_5_5]);
    let (script, recorded) = Script::new().on(&job, [Reply::Declined]).recording();
    let ledger = FakeLedger::capped(Usd::cents(10));
    let _refused = AiClient::scripted(script, clock()).json(&job, &Input { text: "x".repeat(290_000) }, &ledger.paying()).await;
    assert!(recorded.bodies().is_empty(), "insufficient allowance must stop before the vendor sees the request");
    assert!(ledger.reservations().is_empty(), "no paid attempt for an unaffordable request");
}

#[tokio::test]
async fn a_repair_that_crosses_a_price_threshold_reserves_at_the_new_rate() {
    let job = prompt(&[HAIKU_5_5]);
    let (script, recorded) = Script::new().on(&job, [Reply::Declined]).recording();
    let _declined = AiClient::scripted(script, clock()).json(&job, &Input { text: String::new() }, &FakeLedger::open().paying()).await;
    let frame = body_len(recorded.bodies().first().expect("frame"));
    let (script, recorded) = Script::new().on(&job, [Reply::Garbled, Reply::answer(json!({"value":"repaired"}))]).recording();
    let ledger = FakeLedger::open();
    let answer = AiClient::scripted(script, clock()).json(&job, &Input { text: "x".repeat(99_999 - frame) }, &ledger.paying()).await.expect("repaired");
    assert_eq!(answer.answer.value, "repaired");
    let bodies = recorded.bodies();
    let [first, repair] = bodies.as_slice() else { panic!("two native attempts") };
    assert_eq!(body_len(first), 99_999);
    assert!(body_len(repair) >= 100_000);
    let rows = ledger.reservations();
    assert_eq!(rows.len(), 2);
    let [first_receipt, second_receipt] = answer.receipts.as_slice() else { panic!("two ordered receipts") };
    let first = rows.iter().find(|row| row.id == first_receipt.id()).expect("first receipt's reservation");
    let second = rows.iter().find(|row| row.id == second_receipt.id()).expect("repair receipt's reservation");
    assert_eq!(first.held.micro_usd(), 11_550);
    assert_eq!(second.held.micro_usd(), (body_len(repair) as u64 * 550_000).div_ceil(1_000_000) + 2_750);
}

#[tokio::test]
async fn reservation_for_bounds_all_models_and_repairs_and_is_tighter_than_maximum() {
    let job = prompt(&[HAIKU_5_5, LUNA]).with_request_byte_limit(bound(96_000));
    let small = Input { text: "short planning input".into() };
    let quote = job.reservation_for(&small).expect("small input quotes");
    let max_quote = job.maximum_reservation().expect("max quote");
    assert!(quote < max_quote, "per-input quote {quote} must be tighter than ceiling {max_quote}");

    // Every model fails with garbled first + garbled repair (4 paid native holds total):
    // actual holds must never exceed `reservation_for(&small)`.
    let (script, recorded) = Script::new()
        .on(&job, [Reply::Garbled, Reply::Garbled, Reply::Garbled, Reply::Garbled])
        .recording();
    let ledger = FakeLedger::open();
    let err = AiClient::scripted(script, clock())
        .json(&job, &small, &ledger.paying())
        .await
        .expect_err("all four attempts garbled");
    assert_eq!(err.receipts.len(), 4);
    assert_eq!(recorded.bodies().len(), 4);
    assert!(
        held(&ledger) <= quote,
        "recorded holds {} exceeded reservation_for {}",
        held(&ledger),
        quote
    );

    // Works without `request_byte_limit` too, and rejects oversized inputs with `InputTooBig`.
    let unbounded = prompt(&[HAIKU_5_5, LUNA]);
    assert!(unbounded.reservation_for(&small).is_ok());
    let oversized = Input { text: "x".repeat(96_000) };
    assert_eq!(job.reservation_for(&oversized), Err(QuoteRefused::InputTooBig));
}

#[tokio::test]
async fn reservation_for_picture_covers_first_and_repair_with_page_allowance() {
    let job: Prompt<Picture, Answer> = Prompt::new("bounded-picture-quote", "Read this page.", &[HAIKU_5_5, LUNA], 1_000)
        .with_request_byte_limit(bound(96_000));
    let page = Picture::pdf_page(bytes::Bytes::from_static(b"%PDF-1.4 one page"));
    let quote = job.reservation_for(&page).expect("picture quotes");
    assert!(quote < job.maximum_reservation().expect("max picture quote"));

    let ledger = FakeLedger::open();
    let ai = AiClient::scripted(
        Script::new().on(&job, [Reply::Garbled, Reply::Garbled, Reply::Garbled, Reply::answer(json!({"value":"ok"}))]),
        clock(),
    );
    let result = ai.json(&job, &page, &ledger.paying()).await.expect("fallback repaired");
    assert_eq!(result.receipts.len(), 4);
    assert!(
        held(&ledger) <= quote,
        "picture holds {} exceeded reservation_for {}",
        held(&ledger),
        quote
    );
}

#[tokio::test]
async fn oversized_repair_past_headroom_marks_model_unreadable_and_falls_back() {
    // 100 max_tokens -> repair_headroom = 2,848 bytes.
    let job: Prompt<Input, Answer> = Prompt::new("headroom-cap", "Answer JSON.", &[HAIKU_5_5, LUNA], 100)
        .with_request_byte_limit(bound(96_000));
    let input = Input { text: "small".into() };
    let quote = job.reservation_for(&input).expect("quotes");

    // First model returns a 4 KB valid JSON answer rejected by `.validate` (exceeding
    // `repair_headroom = 2,848 B`): repair must be skipped as Mark::Unreadable (zero second
    // hold on Haiku) and Luna answers on the next attempt!
    let huge_bad = "bad-value ".repeat(400);
    let (script, recorded) = Script::new()
        .on(&job, [Reply::answer(json!({"value": huge_bad})), Reply::answer(json!({"value":"from-luna"}))])
        .recording();
    let ledger = FakeLedger::open();
    let answered = AiClient::scripted(script, clock())
        .json(&job, &input, &ledger.paying())
        .validate(|ans: &Answer| {
            if ans.value == "from-luna" { Ok(()) } else { Err("rejected by caller".to_owned()) }
        })
        .await
        .expect("fallback model succeeds after oversized repair skipped");
    assert_eq!(answered.answer.value, "from-luna");
    assert_eq!(answered.answered_by, LUNA);
    assert_eq!(recorded.bodies().len(), 2, "Haiku first ask + Luna first ask (oversized Haiku repair skipped)");
    assert!(held(&ledger) <= quote);
}
