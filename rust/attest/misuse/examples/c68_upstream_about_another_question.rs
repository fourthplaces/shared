// EXPECT: RUNTIME
// MISUSE: a review of page p2 resting on the summary of page p1. The question says what its summary is about (`about = self.page`), so the question has no id:
//   there is nothing to look a row up by, nothing to ask, and nothing to record, so nothing is paid for. (Before, this was checked only if the author remembered `same_question`.)
use misuse::*;
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] summary: Attestation<Word, u64> }
fn main() {
    let s_p1 = draw().record(&Word::new("p1"), Answer::Given(1)).unwrap();
    let r: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let wrong = Review { page: Word::new("p2"), summary: s_p1.clone() };
    match (QuestionId::from_question(&wrong), r.record(&wrong, Answer::Given(true))) {
        (Err(e), Err(_)) => runtime(&format!("no id ({e}); record refused for good")),
        _ => silent("wrong-answer", "a review of p2 resting on the summary of p1 was accepted"),
    }
}
