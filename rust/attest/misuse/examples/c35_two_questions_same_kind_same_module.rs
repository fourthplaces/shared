// EXPECT: COMPILER E0428
// ERR: defined multiple times
// MISUSE: two question types, one kind, one module.
use misuse::*;
#[derive(Question)] #[question(kind = "m.dup.v1", output = ())] struct A(String);
#[derive(Question)] #[question(kind = "m.dup.v1", output = ())] struct B(String);
fn main() {}
