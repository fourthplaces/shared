// EXPECT: COMPILER E0277
// ERR: has no canonical encoding
// MISUSE: a float field in a question.
use misuse::*;
#[derive(Question)] #[question(kind = "m.f.v1", output = ())] struct P { x: f64 }
fn main() {}
