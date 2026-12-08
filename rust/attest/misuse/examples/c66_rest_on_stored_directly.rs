// EXPECT: COMPILER E0277
// ERR: not something an answer can rest on
// MISUSE: rest on a stored row that was never checked current.
use misuse::*;
#[derive(Question)] #[question(kind = "m.q.v1", output = ())] struct Q { about: String, #[question(upstream, about = self.about.clone())] row: Stored<u64> }
fn main() {}
