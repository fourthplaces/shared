// EXPECT: RUNTIME
// MISUSE: every rejection says which check failed and, for the basis, what moved, in words a log line can carry.
use misuse::*;
#[derive(Question)] #[question(kind = "m.review.v1", output = bool)] struct Review { page: Word, #[question(upstream, about = self.page)] summary: Attestation<Word, u64>, #[question(state)] rules: Versioned<()> }
fn main() {
    let review: Attestor<Review, bool> = Attestor::service(crate_name!(), "review", "1").unwrap();
    let up = len("1").ask(&Word::new("abc")).unwrap();
    let q = |rules: &str| Review { page: Word::new("abc"), summary: up.clone(), rules: Versioned::new("rules", rules, ()).unwrap() };
    let row = store(&review.record(&q("2026-10"), Answer::Given(true)).unwrap());
    let moved = row.clone().into_current(&review, &q("2026-11")).unwrap_err().to_string();
    let wrong = row.clone().into_current(&review, &Review { page: Word::new("x"), summary: up.clone(), rules: Versioned::new("rules", "2026-10", ()).unwrap() }).unwrap_err().to_string();
    let other = row.into_current(&Attestor::<Review, bool>::service(crate_name!(), "review", "2").unwrap(), &q("2026-10")).unwrap_err().to_string();
    println!("{moved}\n{wrong}\n{other}");
    if moved.contains("rules@2026-10") && moved.contains("rules@2026-11") && wrong.contains("not the question asked") && other.contains("not today's attestor") {
        runtime("each rejection names its cause; the basis one prints what it lost and what it gained");
    } else { silent("design", "a rejection did not say why"); }
}
