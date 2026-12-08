//! Reading a page (`json` over a `Prompt<Picture, O>`): the same asking as any `json` call with a page attached. The scripted writer replaces the network and nothing
//! else, so the real list, the real hold sizing and the real classification of endings run.

use ai_client::fakes::{Reply, Script};
use ai_client::{AiClient, Picture, Prompt, Reason, HAIKU_5_5, LUNA};
use budget::fakes::FakeLedger;
use budget::Usd;
use bytes::Bytes;
use clock::{Clock, Time};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;

#[derive(Debug, Deserialize, JsonSchema)]
struct PageWords {
    text: String,
}

static READ: Prompt<Picture, PageWords> = Prompt::new("read-page-picture", "Copy the printed words exactly.", &[LUNA, HAIKU_5_5], 4_000);

fn client(script: Script) -> AiClient {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    AiClient::scripted(script, clock)
}

fn page(bytes: usize) -> Picture {
    Picture::pdf_page(Bytes::from(vec![0_u8; bytes]))
}

fn words(text: &str) -> serde_json::Value {
    json!({ "text": text })
}

#[tokio::test]
async fn the_first_model_that_can_see_the_page_reads_it_and_the_answer_comes_with_its_receipt() {
    let script = Script::new().on(&READ, [Reply::answer(words("Resolution No. 1"))]);
    let ai = client(script);
    let spend = FakeLedger::open().paying();
    let Ok(answered) = ai.json(&READ, &page(40_000), &spend).await else { panic!("the page was not read") };
    assert_eq!(answered.answer.text, "Resolution No. 1");
    assert_eq!(answered.answered_by, LUNA);
    assert_eq!(answered.receipts.len(), 1);
}

#[tokio::test]
async fn a_refusal_from_the_first_reader_goes_to_the_second_and_a_different_maker_reads_it() {
    let script = Script::new().on(&READ, [Reply::Declined, Reply::answer(words("Resolution No. 1"))]);
    let ai = client(script);
    let spend = FakeLedger::open().paying();
    let Ok(answered) = ai.json(&READ, &page(40_000), &spend).await else { panic!("the second reader did not read the page") };
    assert_eq!(answered.answered_by, HAIKU_5_5);
    assert_eq!(answered.receipts.len(), 2, "the refusal was billed too");
}

#[tokio::test]
async fn a_page_over_the_limit_and_an_empty_page_are_refused_free_before_any_hold() {
    // No script: a request would panic the scripted writer.
    let ai = client(Script::new());
    let spend = FakeLedger::open().paying();
    let Err(big) = ai.json(&READ, &page(4 * 1024 * 1024 + 1), &spend).await else { panic!("a page over the limit was sent") };
    assert!(matches!(big.reason, Reason::InputTooBig), "{:?}", big.reason);
    assert!(big.receipts.is_empty());
    let Err(empty) = ai.json(&READ, &page(0), &spend).await else { panic!("an empty page was sent") };
    assert!(matches!(empty.reason, Reason::OnOurSide(_)), "{:?}", empty.reason);
    assert_eq!(empty.trouble(), ai_client::Trouble::OurSetup);
    assert!(empty.receipts.is_empty());
}

#[tokio::test]
async fn a_page_is_held_at_its_declared_bound_and_not_at_one_token_a_byte() {
    // 3 MiB of page would hold $0.53 at a token a byte (4 million tokens at $0.10 per million); a cap of one cent only admits it
    // because the page is held at its declared bound.
    let one_cent = Usd::from_micro_usd(10_000).unwrap_or_else(|_| panic!("a cent is a sum"));
    let script = Script::new().on(&READ, [Reply::answer(words("ok"))]);
    let ai = client(script);
    let spend = FakeLedger::open().cap(one_cent);
    let Ok(answered) = ai.json(&READ, &page(3 * 1024 * 1024), &spend).await else { panic!("a 3 MiB page was held at one token a byte") };
    assert_eq!(answered.answer.text, "ok");
}

#[tokio::test]
async fn a_reply_cut_at_the_cap_is_a_typed_ending_and_not_a_short_page() {
    let script = Script::new().on(&READ, [Reply::Cut { partial: true }]);
    let ai = client(script);
    let spend = FakeLedger::open().paying();
    let Err(cut) = ai.json(&READ, &page(40_000), &spend).await else { panic!("a cut reply was read as the page") };
    assert!(matches!(cut.reason, Reason::AnswerTooBig), "{:?}", cut.reason);
}

#[test]
fn the_prompts_digest_is_the_same_for_the_same_text_and_moves_with_the_text() {
    static OTHER: Prompt<Picture, PageWords> = Prompt::new("read-page-picture", "Copy the words.", &[LUNA, HAIKU_5_5], 4_000);
    static SAME_OTHER_MODELS: Prompt<Picture, PageWords> = Prompt::new("read-page-picture", "Copy the printed words exactly.", &[HAIKU_5_5], 1_000);
    assert_ne!(READ.digest(), OTHER.digest());
    assert_eq!(READ.digest(), SAME_OTHER_MODELS.digest(), "a model switch or a cap moved the digest a stored answer is keyed by");
}
