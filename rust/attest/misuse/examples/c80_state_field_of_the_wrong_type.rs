// EXPECT: COMPILER E0308
// ERR: mismatched types
// MISUSE: mark a plain string `state` (no version travelling with a value).
use misuse::*;
#[derive(Question)] #[question(kind = "m.q.v1", output = ())] struct Q { about: String, #[question(state)] s: String }
fn main() {}
