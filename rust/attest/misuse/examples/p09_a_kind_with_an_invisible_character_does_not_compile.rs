// EXPECT: COMPILER msg
// ERR: which an identifier cannot hold
// MISUSE: a question's kind is an identifier like any other name: a zero-width space in it is a compile error naming the character.
use misuse::*;
#[derive(Question)] #[question(kind = "m.thing\u{200b}.v1", output = ())] struct A(String);
fn main() {}
