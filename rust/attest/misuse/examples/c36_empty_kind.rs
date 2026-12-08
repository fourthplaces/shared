// EXPECT: COMPILER msg
// ERR: a question kind is empty
// MISUSE: an empty kind.
use misuse::*;
#[derive(Question)] #[question(kind = "", output = ())] struct A(String);
fn main() {}
