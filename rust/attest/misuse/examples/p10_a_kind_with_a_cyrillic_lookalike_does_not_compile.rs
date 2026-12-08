// EXPECT: COMPILER msg
// ERR: mixes scripts
// MISUSE: a kind with a Cyrillic "a" among Latin letters is a second kind that prints as the first: a compile error.
use misuse::*;
#[derive(Question)] #[question(kind = "m.\u{430}rticle.v1", output = ())] struct A(String);
fn main() {}
