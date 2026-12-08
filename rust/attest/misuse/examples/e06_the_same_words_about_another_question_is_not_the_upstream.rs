// EXPECT: RUNTIME
// MISUSE: (was: early cutoff compares the question too, so the upstream re-asked about a different question with the same words was a different link and the row BasisChanged.) The question says what its summary is about, so an answer about
//   another question with the same words cannot be held at all: no id, and the stored row is not about it. The link still carries the question the answer was about (the basis lists it), so a stored row that was made before this check reads as BasisChanged.
use misuse::*;
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] summary: Attestation<Word, u64> }
fn main() {
    let f = len("1");
    let (a, b) = (f.ask(&Word::new("abc")).unwrap(), f.ask(&Word::new("xyz")).unwrap());
    assert_eq!(a.answer_digest(), b.answer_digest());
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let made = review.record(&Review { page: Word::new("abc"), summary: a.clone() }, Answer::Given(true)).unwrap();
    assert_eq!(made.basis().upstreams()[0].question(), a.question());
    match store(&made).into_current(&review, &Review { page: Word::new("abc"), summary: b.clone() }) {
        Err(Rejection::DifferentQuestion(_)) => runtime("the same words about another question: the question has no id, so the row is not about it"),
        _ => silent("wrong-answer", "an answer about another question accepted"),
    }
}
