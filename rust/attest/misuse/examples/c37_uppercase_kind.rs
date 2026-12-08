// EXPECT: COMPILER msg
// ERR: a question kind has the uppercase letter
// MISUSE: a kind with a space and capitals.
use misuse::*;
#[derive(Question)] #[question(kind = "Not A Kind", output = ())] struct A(String);
fn main() {}
