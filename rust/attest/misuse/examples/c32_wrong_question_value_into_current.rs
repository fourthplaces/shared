// EXPECT: RUNTIME
// MISUSE: check a row against a different question.
use misuse::*;
fn main() {
    let row = store(&len("1").ask(&Word::new("abc")).unwrap());
    match row.into_current(&len("1"), &Word::new("abd")) { Err(Rejection::DifferentQuestion(_)) => runtime("DifferentQuestion"), _ => silent("wrong-answer", "accepted") }
}
