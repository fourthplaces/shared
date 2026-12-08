// EXPECT: COMPILER E0308
// ERR: mismatched types
// MISUSE: read a u64 row as u8 through a u64 attestor.
use misuse::*;
fn main() { let s: Stored<u8> = unimplemented!(); let _ = s.into_current(&len("1"), &Word::new("x")); }
