// EXPECT: COMPILER E0624
// ERR: private
// MISUSE: call the private mint.
use misuse::*;
fn main() { let _ = Attestation::<Word, u64>::mint; }
