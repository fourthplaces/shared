// EXPECT: RUNTIME
// MISUSE: an `Option` of answers is about the one question the `about` names, when there is an answer; an absent answer is not a claim about anything. (The fit's PlaceWords.pick; the gauntlet's `Option<Attestation<..>>` overrides.)
use misuse::*;
#[derive(Question)] #[question(kind = "d.maybe.v1", output = ())] struct Maybe { page: Word, #[question(upstream, about = self.page)] pick: Option<Attestation<Word, u64>> }
fn main() {
    let a = draw().record(&Word::new("a"), Answer::Given(1)).unwrap();
    let r = |page: &str, pick: Option<&Attestation<Word, u64>>| QuestionId::from_question(&Maybe { page: Word::new(page), pick: pick.cloned() }).is_ok();
    if r("a", None) && r("b", None) && r("a", Some(&a)) && !r("b", Some(&a)) { runtime("absent: fine for any page; present: only for its own page") } else { silent("wrong-answer", "a pick for another page was accepted") }
}
