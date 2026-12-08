// EXPECT: COMPILER msg
// ERR: only a question
// MISUSE: a plain value (derive(Encode)) claiming to rest on something.
use misuse::*;
#[derive(Encode)] struct Q { #[question(state)] v: Versioned<()> }
fn main() {}
