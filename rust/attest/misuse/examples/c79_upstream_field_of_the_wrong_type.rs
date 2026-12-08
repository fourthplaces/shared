// EXPECT: COMPILER E0277
// ERR: not something an answer can rest on
// MISUSE: mark a plain string `upstream`.
use misuse::*;
#[derive(Question)] #[question(kind = "m.q.v1", output = ())] struct Q { about: String, #[question(upstream, about = self.about.clone())] s: String }
fn main() {}
