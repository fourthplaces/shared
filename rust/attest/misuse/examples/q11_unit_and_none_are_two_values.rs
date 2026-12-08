// EXPECT: RUNTIME
// MISUSE: `()` and `None` shared one byte in a question's encoding. Two questions with one kind, one holding `()` and the other `None`, are two ids.
//   Attack p4 / b06_generic_ids.
use misuse::*;
mod unit { #[derive(attest::Question)] #[question(kind = "q.same.v1", output = ())] pub struct Q { pub x: () } }
mod none { #[derive(attest::Question)] #[question(kind = "q.same.v1", output = ())] pub struct Q { pub x: Option<u8> } }
fn main() {
    if QuestionId::from_question(&unit::Q { x: () }) == QuestionId::from_question(&none::Q { x: None }) { silent("wrong-answer", "() and None are one value") } else { runtime("two values") }
}
