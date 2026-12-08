// EXPECT: RUNTIME
// MISUSE: the old hole (gauntlet bug B): a question that holds the whole `Attestation` skipped `same_question`, so the proofread of document two rested on the translation of document one and recorded. The check
//   is in the field now, wherever the answer is held, so the question has no id and `record` refuses it for good. Attack m18.
use misuse::*;
#[derive(Question)] #[question(kind = "q.doc.v1", output = String)] struct Doc(String);
#[derive(Question)] #[question(kind = "q.proofread.v1", output = bool)] struct Proofread { doc: Doc, #[question(upstream, about = self.doc)] translation: Attestation<Doc, String> }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let t: Attestor<Doc, String> = Attestor::service(crate_name!(), "translate", "1")?;
    let p: Attestor<Proofread, bool> = Attestor::service(crate_name!(), "proofread", "1")?;
    let (one, two) = (Doc("one".into()), Doc("two".into()));
    let t1 = t.record(&one, Answer::Given("un".into()))?;
    match p.record(&Proofread { doc: two, translation: t1 }, Answer::Given(true)) {
        Ok(_) => silent("wrong-answer", "a proofread of document two rests on the translation of document one, and records"),
        Err(e) => runtime(&format!("refused for good: {e}")),
    }
    Ok(())
}
