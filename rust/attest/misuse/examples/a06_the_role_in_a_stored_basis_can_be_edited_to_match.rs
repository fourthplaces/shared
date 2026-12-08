// EXPECT: SILENT spoof
// MISUSE: whoever can write the table can edit the role in a stored basis to the one the question now rests on, and the swap
//   check (c69) passes. The same trust boundary as c28b: the library defends against stale and mistaken rows, not a
//   writer who knows the format. ACCEPTED.
use misuse::*;
word_of!(String);
fn summarise(p: &Word) -> Answer<String> { Answer::Given(p.0.to_uppercase()) }
fn translate(p: &Word) -> Answer<String> { Answer::Given(p.0.to_uppercase()) }
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] summary: Attestation<Word, String> }
fn main() {
    let s = Function::new(crate_name!(), "summarise", "1", summarise).unwrap().ask(&Word::new("p1")).unwrap();
    let t = Function::new(crate_name!(), "translate", "1", translate).unwrap().ask(&Word::new("p1")).unwrap();
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let mut row = serde_json::to_value(&review.record(&Review { page: Word::new("p1"), summary: s.clone() }, Answer::Given(true)).unwrap()).unwrap();
    row["basis"]["upstream"][0]["role"]["name"] = json!("translate");
    let stored: Stored<bool> = serde_json::from_value(row).unwrap();
    match stored.into_current(&review, &Review { page: Word::new("p1"), summary: t.clone() }) {
        Ok(_) => silent("spoof", "a row whose basis was edited by hand is current for the swapped upstream"),
        Err(_) => runtime("refused"),
    }
}
