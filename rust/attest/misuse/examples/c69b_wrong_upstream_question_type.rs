// EXPECT: COMPILER E0308
// ERR: mismatched types
// MISUSE: hand a translation (a different question type) where a summary is expected: caught by the compiler when the questions are different types.
use misuse::*;
#[derive(Question)] #[question(kind = "m.summarise.v1", output = String)] struct Summarise(String);
#[derive(Question)] #[question(kind = "m.translate.v1", output = String)] struct Translate(String);
#[derive(Question)] #[question(kind = "m.review.v1", output = ())] struct Review { #[question(upstream, about = Summarise("p1".into()))] summary: Attestation<Summarise, String> }
fn main() {
    let t: Attestor<Translate, String> = Attestor::service(crate_name!(), "translate", "1").unwrap();
    let t = t.record(&Translate("p1".into()), Answer::Given("hola".into())).unwrap();
    let _ = Review { summary: t.clone() };
}
