// EXPECT: COMPILER E0277
// ERR: FromStr
// MISUSE: parse an AttestorId from text.
use misuse::*;
fn main() { let _: AttestorId = "at1.human:00".parse().unwrap(); }
