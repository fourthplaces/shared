// EXPECT: COMPILER E0308
// ERR: mismatched types
// MISUSE: compare a QuestionId with an AttestorId.
use misuse::*;
fn main() { let a = QuestionId::from_question(&Word::new("x")); let d = *draw().id(); let _ = a == d; }
