// EXPECT: COMPILER E0451
// ERR: private
// MISUSE: build an Attestor from a struct literal, to pick a capability the constructors did not.
use misuse::*;
fn main() { let _ = Attestor::<Word, u64> { reader: loop {} }; }
