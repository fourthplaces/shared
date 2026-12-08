// EXPECT: COMPILER msg
// ERR: private fields
// MISUSE: build an Attestation from a struct literal.
use misuse::*;
fn main() { let _ = Attestation::<Word, u64> { answer: Answer::Given(1u64) }; }
