// EXPECT: COMPILER msg
// ERR: `about` belongs on an `upstream` field
// MISUSE: `about` says what an upstream answer is about; on a plain field there is nothing to be about.
use misuse::*;
#[derive(Question)] #[question(kind = "d.bad.v1", output = ())] struct Bad { #[question(about = Word::new("x"))] page: String }
fn main() {}
