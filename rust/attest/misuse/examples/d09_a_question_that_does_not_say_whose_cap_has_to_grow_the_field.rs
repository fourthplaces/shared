// EXPECT: RUNTIME
// MISUSE: the fit's Reserve.cap: the question held a cap answer and never said whose, so any payer's cap admitted any reservation and the row was served as current. The fix `about` forces is a field that says it (`payer`).
use misuse::*;
#[derive(Question)] #[question(kind = "d.payer.v1", output = u64)] struct Payer { id: String }
#[derive(Question)] #[question(kind = "d.reserve.v1", output = ())] struct Reserve { amount: u64, payer: Payer, #[question(upstream, about = self.payer)] cap: Attestation<Payer, u64> }
fn main() {
    let ops: Attestor<Payer, u64> = Attestor::human(crate_name!(), "person:ops", "caps-v1").unwrap();
    let (w1, w2) = (ops.record(&Payer { id: "w1".into() }, Answer::Given(100)).unwrap(), ops.record(&Payer { id: "w2".into() }, Answer::Given(1_000_000)).unwrap());
    let r = |payer: &str, cap: &Attestation<Payer, u64>| QuestionId::from_question(&Reserve { amount: 40, payer: Payer { id: payer.into() }, cap: cap.clone() }).is_ok();
    if r("w1", &w1) && !r("w1", &w2) { runtime("w1's reservation under w1's cap: fine; under w2's cap: no id") } else { silent("wrong-answer", "a reservation was admitted under another payer's cap") }
}
