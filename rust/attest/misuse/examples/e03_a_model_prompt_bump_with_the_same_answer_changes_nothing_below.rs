// EXPECT: RUNTIME
// MISUSE: early cutoff through a model: a new prompt gives a new attestor id but the same role, and the same answer leaves the downstream row current.
use misuse::*;
word_of!(String);
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] summary: Attestation<Word, String> }
fn main() {
    let summariser = |prompt: &'static str| Attestor::<Word, String>::model(crate_name!(), ModelConfig { name: "summariser", model: "m-1", prompt, schema: "{}", prompt_digest: "d", parameters: &[] }).unwrap();
    let (p1, p2) = (summariser("Summarise."), summariser("Summarise briefly."));
    assert_ne!(p1.id(), p2.id());
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let w = Word::new("p");
    let (s1, s2) = (p1.record(&w, Answer::Given("same words".into())).unwrap(), p2.record(&w, Answer::Given("same words".into())).unwrap());
    let q = |s: &Attestation<Word, String>| Review { page: Word::new("p"), summary: s.clone() };
    let made = review.record(&q(&s1), Answer::Given(true)).unwrap();
    match store(&made).into_current(&review, &q(&s2)) { Ok(_) => runtime("a prompt bump with the same answer left the review current"), Err(_) => silent("churn", "re-asked for nothing") }
}
