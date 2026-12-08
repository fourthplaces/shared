// EXPECT: COMPILER E0277
// ERR: Deserialize
// MISUSE: deserialize an Attestation.
use misuse::*;
fn main() { let _: Attestation<Word, u64> = serde_json::from_str("{}").unwrap(); }
