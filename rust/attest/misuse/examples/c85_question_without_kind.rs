// EXPECT: COMPILER msg
// ERR: needs a name
// MISUSE: a question with no kind.
use misuse::*;
#[derive(Question)] struct Q(String);
fn main() {}
