// EXPECT: COMPILER E0616
// ERR: private
// MISUSE: assign to a field of an Attestation.
use misuse::*;
fn main() { let mut a = draw().record(&Word::new("x"), Answer::Given(1)).unwrap(); a.answer = Answer::Given(2); }
