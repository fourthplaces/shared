// EXPECT: COMPILER msg
// ERR: given twice
// MISUSE: a question that names its kind twice.
use misuse::*;
#[derive(Question)] #[question(kind = "m.a.v1", kind = "m.b.v1")] struct Q(String);
fn main() {}
