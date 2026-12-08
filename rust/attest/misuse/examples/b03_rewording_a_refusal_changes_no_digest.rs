// EXPECT: SILENT churn
// MISUSE: the detail text of a Declined is for people: two refusals with different words have one digest (a draw is a draw), but a link to a refusal remembers its words, because a function may read them (q22b), so what rests on a reworded refusal is re-asked.
//   ACCEPTED: this is the price of letting a function read the words; before gauntlet fix C a reworded refusal re-asked nothing and a function that read the words was served a stale row.
use misuse::*;
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] said: Attestation<Word, u64> }
fn main() {
    let d = draw();
    let w = Word::new("p");
    let refused = |why: &str| Answer::Declined { detail: why.into() };
    let (a, b) = (d.record(&w, refused("I cannot help with that")).unwrap(), d.record(&w, refused("Sorry, no.")).unwrap());
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let q = |s: &Attestation<Word, u64>| Review { page: Word::new("p"), said: s.clone() };
    let made = review.record(&q(&a), Answer::Given(true)).unwrap();
    assert_eq!(a.answer_digest(), b.answer_digest());
    if store(&made).into_current(&review, &q(&b)).is_ok() { runtime("reworded refusal: downstream still current"); } else { silent("churn", "a reworded refusal re-asks what rests on it, though both are one draw"); }
}
