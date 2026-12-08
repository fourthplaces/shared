// EXPECT: RUNTIME
// MISUSE: a ruling on one answer carries the id of the question it rules on (`of_input`), and `about = self.of_input` holds the held answer to it: a ruling that names one question and holds an answer to another is refused. (The fit's Withdraw.)
use misuse::*;
#[derive(Question)] #[question(kind = "d.withdraw.v1", output = ())] struct Withdraw { of_input: QuestionId, of_answer: AnswerDigest, #[question(upstream, about = self.of_input)] target: Attestation<Word, u64> }
fn main() {
    let d = draw();
    let (a, b) = (d.record(&Word::new("a"), Answer::Given(1)).unwrap(), d.record(&Word::new("b"), Answer::Given(1)).unwrap());
    let of = |named: &Attestation<Word, u64>, held: &Attestation<Word, u64>| Withdraw { of_input: *named.question(), of_answer: *named.answer_digest(), target: held.clone() };
    if QuestionId::from_question(&of(&a, &a)).is_ok() && QuestionId::from_question(&of(&a, &b)).is_err() { runtime("names a, holds a: fine; names a, holds b: no id") } else { silent("wrong-answer", "a ruling on one question holding the answer to another") }
}
