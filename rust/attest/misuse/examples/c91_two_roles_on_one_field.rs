// EXPECT: COMPILER msg
// ERR: one role
// MISUSE: a field that is both `upstream` and `state` (`set` may qualify `upstream`, and nothing else).
use misuse::*;
#[derive(Question)] #[question(kind = "m.q.v1", output = ())] struct Q { about: String, #[question(upstream, state)] x: Vec<u64> }
fn main() {}
