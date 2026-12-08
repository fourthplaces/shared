// EXPECT: COMPILER E0277
// ERR: a question cannot say that the answer in this field is about
// MISUSE: `about` is type-checked against the answer it stands for: a `String` is not the question a `Word` answer is about.
use misuse::*;
#[derive(Question)] #[question(kind = "d.bad.v1", output = ())] struct Bad { page: String, #[question(upstream, about = self.page.clone())] summary: Attestation<Word, u64> }
fn main() {}
