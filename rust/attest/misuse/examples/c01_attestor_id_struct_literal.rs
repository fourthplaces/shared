// EXPECT: COMPILER E0451
// ERR: private
// MISUSE: write an AttestorId as a struct literal.
use misuse::*;
fn main() { let _ = AttestorId { digest: [0u8; 32] }; }
