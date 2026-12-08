// EXPECT: RUNTIME
// MISUSE: (weight audit pressure test, R8 as built.) The kind label is part of a `Role`, so a function "triage" replaced by a service
//   (or a model) "triage" that says the same words is a different role, and everything resting on it moves. That is the swap
//   guard (a person standing in for a model, a vendor standing in for our own code), not an accident of the cut: removing the
//   kind type did not remove the kind from the role. Whether the role should instead be "the job" is the open R8 question.
use misuse::*;
fn triage(_: &Word) -> Answer<u64> { Answer::Given(1) }
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] said: Attestation<Word, u64> }
fn main() {
    let w = Word::new("p");
    let ours = Function::new(crate_name!(), "triage", "1", triage).unwrap().ask(&w).unwrap();
    let vendor = Attestor::<Word, u64>::service(crate_name!(), "triage", "1").unwrap().record(&w, Answer::Given(1)).unwrap();
    assert_eq!(ours.answer_digest(), vendor.answer_digest());
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let made = review.record(&Review { page: Word::new("p"), said: ours.clone() }, Answer::Given(true)).unwrap();
    match store(&made).into_current(&review, &Review { page: Word::new("p"), said: vendor.clone() }) {
        Err(Rejection::BasisChanged { .. }) => runtime("same name, same words, other kind: a new role, BasisChanged"),
        _ => silent("wrong-answer", "a vendor's words were accepted in place of our function's"),
    }
}
