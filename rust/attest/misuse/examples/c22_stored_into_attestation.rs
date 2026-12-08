// EXPECT: COMPILER E0277
// ERR: is not satisfied
// MISUSE: convert a Stored into an Attestation.
use misuse::*;
fn main() { let s: Stored<u64> = unimplemented!(); let _: Attestation<Word, u64> = s.into(); }
