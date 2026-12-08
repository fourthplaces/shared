// EXPECT: COMPILER E0277
// ERR: Default
// MISUSE: Answer::default().
use misuse::*;
fn main() { let _: Answer<u64> = Default::default(); }
