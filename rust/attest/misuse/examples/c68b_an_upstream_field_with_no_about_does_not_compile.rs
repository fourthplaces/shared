// EXPECT: COMPILER msg
// ERR: an upstream field must say what its answer is about
// MISUSE: the old unchecked path: hold an answer and say nothing about what it is about (it used to be `other_question()`, "a stated choice"). There is no such choice now: an upstream field
//   without `about` is a compile error, so nothing can be held unchecked.
use misuse::*;
#[derive(Question)] #[question(kind = "m.review.v1", output = ())] struct Review { page: Word, #[question(upstream)] summary: Attestation<Word, u64> }
fn main() { let _ = Review { page: Word::new("p"), summary: draw().record(&Word::new("p"), Answer::Given(1)).unwrap() }; }
