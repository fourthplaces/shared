// EXPECT: COMPILER E0277
// ERR: Deserialize
// MISUSE: deserialize an Identity (to forge one from a registry row).
use misuse::*;
fn main() { let _: Identity = serde_json::from_str("{}").unwrap(); }
