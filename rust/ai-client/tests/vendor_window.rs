//! A model's absence must not disable unrelated work through the same vendor.
use ai_client::{AiClient, Prompt, Reason, HAIKU_5_5, LUNA, TEXT_EMBEDDING_3_SMALL};
use ai_client::fakes::{Reply, Script};
use budget::fakes::FakeLedger;
use clock::{Clock, Time};

static FIRST: Prompt<String, String> = Prompt::new("window-first", "Answer.", &[LUNA, HAIKU_5_5], 100);
static OTHER: Prompt<String, String> = Prompt::new("window-other", "Answer.", &[HAIKU_5_5], 100);

#[tokio::test]
async fn missing_model_stops_its_call_but_not_another_model_or_embeddings() {
    let script = Script::new()
        .on(&FIRST, [Reply::ModelGone])
        .on(&OTHER, [Reply::answer("available")])
        .on(&TEXT_EMBEDDING_3_SMALL, [Reply::vectors(vec![vec![1.0, 0.0]])]);
    let ai = AiClient::scripted(script, Clock::manual(Time::UNIX_EPOCH).0);
    let ledger = FakeLedger::open();
    let spend = ledger.paying();
    let Err(failed) = ai.json(&FIRST, &"hello".to_owned(), &spend).await else { panic!("missing model answered") };
    assert!(matches!(failed.reason, Reason::OnOurSide(_)));
    assert_eq!(failed.receipts.len(), 1, "the missing model is reported, not repaired or silently replaced");
    let Ok(answered) = ai.json(&OTHER, &"hello".to_owned(), &spend).await else { panic!("unrelated model was disabled") };
    assert_eq!(answered.answer, "available");
    assert!(ai.embed(&TEXT_EMBEDDING_3_SMALL, &["hello"], &spend).await.is_ok());
    assert_eq!(ledger.reservations().len(), 3);
}

#[tokio::test]
async fn bad_key_and_empty_account_still_stop_all_calls_to_that_vendor() {
    for failure in [Reply::KeyRefused, Reply::OutOfCredit] {
        let script = Script::new().on(&FIRST, [failure]);
        let ai = AiClient::scripted(script, Clock::manual(Time::UNIX_EPOCH).0);
        let ledger = FakeLedger::open();
        let spend = ledger.paying();
        let Err(first) = ai.json(&FIRST, &"hello".to_owned(), &spend).await else { panic!("account failure answered") };
        assert_eq!(first.receipts.len(), 1);
        let Err(other) = ai.json(&OTHER, &"hello".to_owned(), &spend).await else { panic!("closed vendor answered") };
        assert!(other.receipts.is_empty());
        let Err(embed) = ai.embed(&TEXT_EMBEDDING_3_SMALL, &["hello"], &spend).await else { panic!("closed vendor embedded") };
        assert!(embed.receipts.is_empty());
        assert_eq!(ledger.reservations().len(), 1);
    }
}
