// EXPECT: RUNTIME
// MISUSE: a withdrawal names the exact answer it withdraws, so withdrawing one draw is not withdrawing another and the two rows do not overwrite each other.
use misuse::*;
#[derive(Question)] #[question(kind = "m.withdraw.v1", output = String)]
struct Withdraw { of_input: QuestionId, of_attestor: AttestorId, of_answer: AnswerDigest, #[question(upstream, about = self.of_input)] target: Attestation<Word, u64> }
fn of(t: &Attestation<Word, u64>) -> Withdraw { Withdraw { of_input: *t.question(), of_attestor: *t.attestor(), of_answer: *t.answer_digest(), target: t.clone() } }
fn main() {
    let d = draw();
    let w = Word::new("x");
    let (a, b) = (d.record(&w, Answer::Given(1)).unwrap(), d.record(&w, Answer::Given(2)).unwrap());
    let person: Attestor<Withdraw, String> = Attestor::human(crate_name!(), "operator:7", "g1").unwrap();
    let (wa, wb) = (person.record(&of(&a), Answer::Given("no".into())).unwrap(), person.record(&of(&b), Answer::Given("no".into())).unwrap());
    if wa.question() != wb.question() && store(&wa).into_current(&person, &of(&b)).is_err() { runtime("two draws, two withdrawals, two rows"); } else { silent("wrong-answer", "withdrawals collided"); }
}
