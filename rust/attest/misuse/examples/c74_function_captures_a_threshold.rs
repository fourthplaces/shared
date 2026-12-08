// EXPECT: COMPILER E0308
// ERR: expected fn pointer
// MISUSE: (was: an identity() that forgot `threshold`) a function that reads a setting held outside the question. A function
//   pointer cannot capture one.
use misuse::*;
fn main() {
    let threshold = 5u64;
    let _ = Function::new(crate_name!(), "long-enough", "1", move |w: &Word| Answer::Given(w.0.len() as u64 >= threshold));
}
