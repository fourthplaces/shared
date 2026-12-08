// EXPECT: RUNTIME
// MISUSE: a pure function whose answer cannot be stored fails `ask`, with no attestation to store.
use misuse::*;
word_of!(f64);
fn nan(_: &Word) -> Answer<f64> { Answer::Given(f64::NAN) }
fn main() {
    let f = Function::new(crate_name!(), "nan", "1", nan).unwrap();
    match f.ask(&Word::new("x")) { Err(e) => runtime(&format!("ask refused: {e}")), Ok(_) => silent("poison", "recorded") }
}
