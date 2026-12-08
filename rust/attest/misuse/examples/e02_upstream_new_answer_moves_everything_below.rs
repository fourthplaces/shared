// EXPECT: RUNTIME
// MISUSE: the other half of early cutoff: the upstream is re-made and says something else, so the row that rests on it is BasisChanged.
use misuse::*;
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] summary: Attestation<Word, u64> }
fn main() {
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let (a, b) = (draw().record(&Word::new("abc"), Answer::Given(3)).unwrap(), draw().record(&Word::new("abc"), Answer::Given(4)).unwrap());
    let q = |s: &Attestation<Word, u64>| Review { page: Word::new("abc"), summary: s.clone() };
    let made = review.record(&q(&a), Answer::Given(true)).unwrap();
    match store(&made).into_current(&review, &q(&b)) { Err(Rejection::BasisChanged { .. }) => runtime("BasisChanged"), _ => silent("wrong-answer", "stale review served") }
}
