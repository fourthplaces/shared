// EXPECT: COMPILER msg
// ERR: every field is something it rests on
// MISUSE: a question whose every field is upstream (the README's adjudication recipe, written without the page). Its id was the kind alone, so
//   one stored row stood for every page, and a refresh asked all of them again on every pass. Attack m06 / p0 / brk2.
use attest::*;
#[derive(Question)] #[question(kind = "q.page.v1", output = String)] struct Page(String);
#[derive(Question)] #[question(kind = "q.adjudicate.v1", output = ())]
struct Adjudicate { #[question(upstream, about = Page("p".into()))] model: Attestation<Page, String>, #[question(upstream, about = Page("p".into()))] person: Attestation<Page, String> }
fn main() {}
