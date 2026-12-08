// EXPECT: RUNTIME
// MISUSE: a review rests on the summariser's answer; the translator says exactly the same words to the same question and is
//   handed in its place. (Was a compile error through a type per answerer; a single Attestor type has no such type, so
//   the upstream remembers the ROLE that gave the answer and the swap is BasisChanged at run time.)
use misuse::*;
word_of!(String);
fn summarise(p: &Word) -> Answer<String> { Answer::Given(p.0.to_uppercase()) }
fn translate(p: &Word) -> Answer<String> { Answer::Given(p.0.to_uppercase()) }
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] summary: Attestation<Word, String> }
fn main() {
    let s = Function::new(crate_name!(), "summarise", "1", summarise).unwrap().ask(&Word::new("p1")).unwrap();
    let t = Function::new(crate_name!(), "translate", "1", translate).unwrap().ask(&Word::new("p1")).unwrap();
    assert_eq!(s.answer_digest(), t.answer_digest());
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let made = review.record(&Review { page: Word::new("p1"), summary: s.clone() }, Answer::Given(true)).unwrap();
    match store(&made).into_current(&review, &Review { page: Word::new("p1"), summary: t.clone() }) {
        Err(Rejection::BasisChanged { .. }) => runtime("same words from another role: BasisChanged"),
        _ => silent("wrong-answer", "the translator's words were accepted in place of the summariser's"),
    }
}
