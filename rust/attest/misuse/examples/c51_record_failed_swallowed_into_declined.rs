// EXPECT: SILENT wrong-answer
// MISUSE: map a provider outage into a Declined answer, which is then stored as current forever. ACCEPTED: no type-level
//   cure; the doc says an outage is the caller's own error and never reaches `record`, never an answer.
use misuse::*;
word_of!(bool);
fn main() {
    let flaky: Attestor<Word, bool> = Attestor::service(crate_name!(), "flaky", "1").unwrap();
    let provider: Result<bool, &str> = Err("503 from provider");
    let answer = match provider { Ok(b) => Answer::Given(b), Err(e) => Answer::Declined { detail: e.into() } };
    let a = flaky.record(&Word::new("x"), answer).unwrap();
    silent("wrong-answer", &format!("a 503 is now a current, stored answer: {:?}", a.answer()));
}
