// EXPECT: SILENT wrong-answer
// MISUSE: two models that do different jobs given one `name`: the name is the role, and a reused name is one role, so an answer that rests on one
//   is current for the other when the words agree. ACCEPTED: the name is the author's declaration of what the model is for.
use misuse::*;
word_of!(String);
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] said: Attestation<Word, String> }
fn main() {
    let model = |model: &str, prompt: &'static str| Attestor::<Word, String>::model(crate_name!(), ModelConfig { name: "judge", model, prompt, schema: "{}", prompt_digest: "d", parameters: &[] }).unwrap();
    let w = Word::new("p");
    let (a, b) = (model("m-1", "Is it urgent?").record(&w, Answer::Given("yes".into())).unwrap(), model("m-2", "Is it spam?").record(&w, Answer::Given("yes".into())).unwrap());
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let made = review.record(&Review { page: Word::new("p"), said: a.clone() }, Answer::Given(true)).unwrap();
    match store(&made).into_current(&review, &Review { page: Word::new("p"), said: b.clone() }) {
        Ok(_) => silent("wrong-answer", "the 'is it spam' answer is current for a row that rested on 'is it urgent' (one role name)"),
        Err(_) => runtime("refused"),
    }
}
