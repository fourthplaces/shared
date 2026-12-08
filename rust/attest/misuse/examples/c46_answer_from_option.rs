// EXPECT: COMPILER E0277
// ERR: From<Option
// MISUSE: Answer::from(Option).
use misuse::*;
fn main() { let _: Answer<u64> = Some(1u64).into(); }
