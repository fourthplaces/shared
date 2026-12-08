// EXPECT: COMPILER E0277
// ERR: not something an answer can rest on
// MISUSE: launder an upstream out of a stored row's basis (an answer nobody produced) and rest on it.
use misuse::*;
#[derive(Question)]
#[question(kind = "m.q.v1", output = ())]
struct Q { about: String, #[question(upstream, about = self.about.clone())] up: Link }
fn main() {}
