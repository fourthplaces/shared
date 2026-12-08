// EXPECT: RUNTIME
// MISUSE: (slim: there is no reason to differ on.) "Not given" and a sentinel `Given(0)` are different answers: a row that rests on
//   one is BasisChanged when handed the other.
use misuse::*;
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] said: Attestation<Word, u64> }
fn main() {
    let d = draw();
    let w = Word::new("p");
    let (a, b) = (d.record(&w, Answer::Declined { detail: "no".into() }).unwrap(), d.record(&w, Answer::Given(0)).unwrap());
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let q = |s: &Attestation<Word, u64>| Review { page: Word::new("p"), said: s.clone() };
    let made = review.record(&q(&a), Answer::Given(true)).unwrap();
    match store(&made).into_current(&review, &q(&b)) {
        Err(Rejection::BasisChanged { .. }) => runtime("not given and Given(0) are different answers"),
        _ => silent("wrong-answer", "Given(0) was accepted where a Declined was rested on"),
    }
}
