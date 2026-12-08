// EXPECT: COMPILER E0599
// ERR: no method named `record`
// MISUSE: `attestor.clone()` to get a second pen. An Attestor is not Clone; method lookup finds the Reader's `clone` through
//   Deref, so the copy is a Reader, which cannot record. Surprising, and a compile error rather than a silent one.
use misuse::*;
fn main() {
    let a = draw();
    let copy = a.clone();
    let _ = copy.record(&Word::new("x"), Answer::Given(1));
}
