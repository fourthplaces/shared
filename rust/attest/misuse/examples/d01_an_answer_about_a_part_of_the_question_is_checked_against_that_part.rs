// EXPECT: RUNTIME
// MISUSE: the question names a span of a page, the memo is about the page: `about = Page(self.at.page.clone())` builds the question the memo must answer from what the question already holds, once, on the field. A memo of another
//   page is refused wherever the question is turned into an id. (The fit's Proposal.memo; the gauntlet's "page that is a part of this question".)
use misuse::*;
#[derive(Question, Clone)] #[question(kind = "d.page.v1", output = u64)] struct Page(String);
#[derive(Encode, Clone)] struct Span { page: String, start: u64 }
#[derive(Question)] #[question(kind = "d.proposal.v1", output = ())] struct Proposal { at: Span, #[question(upstream, about = Page(self.at.page.clone()))] memo: Attestation<Page, u64> }
fn main() {
    let memo = |p: &str| draw_page().record(&Page(p.into()), Answer::Given(1)).unwrap();
    let ok = QuestionId::from_question(&Proposal { at: Span { page: "p1".into(), start: 0 }, memo: memo("p1") });
    let wrong = QuestionId::from_question(&Proposal { at: Span { page: "p1".into(), start: 0 }, memo: memo("p2") });
    if ok.is_ok() && wrong.is_err() { runtime(&format!("a memo of the page is accepted; a memo of another page: {}", wrong.unwrap_err())) } else { silent("wrong-answer", "a memo of another page was accepted") }
}
fn draw_page() -> Attestor<Page, u64> { Attestor::service(crate_name!(), "draw", "1").unwrap() }
