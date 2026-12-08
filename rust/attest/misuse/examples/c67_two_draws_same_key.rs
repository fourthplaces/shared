// EXPECT: SILENT design
// MISUSE: two draws of one attestor on one question. ACCEPTED, documented: both are real; the row key (question, attestor)
//   cannot hold both; `answer_digest()` tells them apart and which to keep is the caller's rule.
use misuse::*;
fn main() {
    let (d, w) = (draw(), Word::new("x"));
    let (a, b) = (d.record(&w, Answer::Given(0)).unwrap(), d.record(&w, Answer::Given(1)).unwrap());
    let both = store(&a).into_current(&d, &w).is_ok() && store(&b).into_current(&d, &w).is_ok();
    silent("design", &format!("two different answers under one (question, attestor) key (digests differ: {}); both promote to current: {both}", a.answer_digest() != b.answer_digest()));
}
