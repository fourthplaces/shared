// EXPECT: RUNTIME
// MISUSE: the role includes the crate that wrote it: another crate's function of the same name and the same words is not the upstream.
use misuse::*;
use rs_owner as owner;
fn count(s: &owner::Sentence) -> Answer<u64> { Answer::Given(s.0.split_whitespace().count() as u64) }
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { s: owner::Sentence, #[question(upstream, about = self.s)] count: Attestation<owner::Sentence, u64> }
fn main() {
    let mine = Function::new(crate_name!(), "owner-count", "1", count).unwrap();
    let theirs = owner::counter();
    let q = owner::Sentence("one two".into());
    let (a, b) = (theirs.ask(&q).unwrap(), mine.ask(&q).unwrap());
    assert_eq!(a.answer_digest(), b.answer_digest());
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let made = review.record(&Review { s: owner::Sentence("one two".into()), count: a.clone() }, Answer::Given(true)).unwrap();
    match store(&made).into_current(&review, &Review { s: owner::Sentence("one two".into()), count: b.clone() }) {
        Err(Rejection::BasisChanged { .. }) => runtime("same name and words from another crate: BasisChanged"),
        _ => silent("spoof", "another crate's function accepted as the owner's"),
    }
}
