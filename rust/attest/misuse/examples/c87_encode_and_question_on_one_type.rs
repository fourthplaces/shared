// EXPECT: COMPILER E0119
// ERR: conflicting implementations
// MISUSE: derive both on one struct.
use misuse::*;
#[derive(Encode, Question)] #[question(kind = "m.q.v1", output = ())] struct Q(String);
fn main() {}
