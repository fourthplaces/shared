// EXPECT: RUNTIME
// MISUSE: a NaN answer.
use misuse::*;
word_of!(f64);
fn main() {
    let n: Attestor<Word, f64> = Attestor::service(crate_name!(), "nan", "1").unwrap();
    match n.record(&Word::new("x"), Answer::Given(f64::NAN)) { Err(e) => runtime(&format!("refused before anything can be stored: {e}")), Ok(_) => silent("poison", "NaN recorded") }
}
