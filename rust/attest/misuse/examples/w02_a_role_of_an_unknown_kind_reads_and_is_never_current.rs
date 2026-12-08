// EXPECT: RUNTIME
// MISUSE: (slim: a role's kind is a label, and the crate keeps no list of kinds to check it against.) A stored basis link whose
//   role names a kind no live attestor has READS (it was an Err when the kinds were an enum), and it can never be current:
//   a role is compared whole, so the row is BasisChanged.
use misuse::*;
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] said: Attestation<Word, u64> }
fn main() {
    let said = draw().record(&Word::new("p"), Answer::Given(1)).unwrap();
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let q = Review { page: Word::new("p"), said: said.clone() };
    let mut row = serde_json::to_value(&review.record(&q, Answer::Given(true)).unwrap()).unwrap();
    row["basis"]["upstream"][0]["role"]["kind"] = json!("alien");
    let stored: Stored<bool> = match serde_json::from_value(row) { Ok(s) => s, Err(e) => return silent("design", &format!("refused at read: {e}")) };
    match stored.into_current(&review, &q) {
        Err(Rejection::BasisChanged { .. }) => runtime("reads; an unknown kind is BasisChanged, never current"),
        _ => silent("wrong-answer", "a role of an unknown kind was accepted as current"),
    }
}
