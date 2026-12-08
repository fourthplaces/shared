// EXPECT: COMPILER msg
// ERR: supports structs only
// MISUSE: derive(Question) on an enum: a question names its fields. (An enum is a field of one, with derive(Encode).)
use misuse::*;
#[derive(Question)] #[question(kind = "m.e.v1", output = ())] enum Q { A, B }
fn main() {}
