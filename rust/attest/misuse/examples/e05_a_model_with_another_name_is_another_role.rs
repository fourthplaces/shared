// EXPECT: RUNTIME
// MISUSE: two models answer one question in the same words; the one resting on `triage` is not current for `urgency`.
use misuse::*;
word_of!(String);
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] said: Attestation<Word, String> }
fn main() {
    let model = |name: &'static str| Attestor::<Word, String>::model(crate_name!(), ModelConfig { name, model: "m-1", prompt: "p", schema: "{}", prompt_digest: "d", parameters: &[] }).unwrap();
    let w = Word::new("p");
    let (a, b) = (model("triage").record(&w, Answer::Given("urgent".into())).unwrap(), model("urgency").record(&w, Answer::Given("urgent".into())).unwrap());
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let made = review.record(&Review { page: Word::new("p"), said: a.clone() }, Answer::Given(true)).unwrap();
    match store(&made).into_current(&review, &Review { page: Word::new("p"), said: b.clone() }) {
        Err(Rejection::BasisChanged { .. }) => runtime("BasisChanged"),
        _ => silent("wrong-answer", "crossed"),
    }
}
