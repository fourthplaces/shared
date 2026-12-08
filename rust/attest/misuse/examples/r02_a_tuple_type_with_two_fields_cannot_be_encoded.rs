// EXPECT: COMPILER msg
// ERR: tuple type with two or more fields
// MISUSE: a tuple-struct question whose two String fields are swapped in a refactor: positions are all it has, so the swap kept the id. Refused at the derive; a
//   single-field tuple type (the `Sentence(String)` of the README) has nothing to swap and is fine.
use misuse::*;
#[derive(Question)] #[question(kind = "m.rel.v1", output = ())] struct Q(String, String);
fn main() {}
