// EXPECT: COMPILER E0624
// ERR: private
// MISUSE: call the crate-private parser.
use misuse::*;
fn main() { let _ = AttestorId::parse("at1.human:00"); }
