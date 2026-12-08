// EXPECT: RUNTIME
// MISUSE: an `about` that builds a question which itself holds an answer about the wrong thing: the expected question has no id either, and the finding says where (`.about`'s own field), not "the held answer differs".
use misuse::*;
#[derive(Question, Clone)] #[question(kind = "d.page.v1", output = u64)] struct Page(String);
#[derive(Question)] #[question(kind = "d.layout.v1", output = u64)] struct Layout { page: Page, #[question(upstream, about = self.page)] hint: Attestation<Page, u64> }
#[derive(Question)] #[question(kind = "d.apply.v1", output = ())] struct Apply { layout: Layout, #[question(upstream, about = self.layout)] learned: Attestation<Layout, u64> }
fn main() {
    let p: Attestor<Page, u64> = Attestor::service(crate_name!(), "p", "1").unwrap();
    let l: Attestor<Layout, u64> = Attestor::service(crate_name!(), "l", "1").unwrap();
    let h = |s: &str| p.record(&Page(s.into()), Answer::Given(1)).unwrap();
    let layout = |page: &str, hint: &str| Layout { page: Page(page.into()), hint: h(hint) };
    let learned = l.record(&layout("a", "a"), Answer::Given(5)).unwrap();
    let ok = QuestionId::from_question(&Apply { layout: layout("a", "a"), learned: learned.clone() }).is_ok();
    let inner_wrong = QuestionId::from_question(&Apply { layout: layout("a", "b"), learned }).unwrap_err().to_string();
    if ok && inner_wrong.contains("layout.hint") { runtime(&format!("{inner_wrong}")) } else { silent("wrong-answer", &inner_wrong) }
}
