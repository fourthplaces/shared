// EXPECT: SILENT churn
// MISUSE: smuggle a float in as its bits. ACCEPTED: fails safe (extra re-asks), never serves a wrong answer.
use misuse::*;
#[derive(Question)] #[question(kind = "m.fb.v1", output = ())] struct P { bits: u64 }
fn main() {
    let (a, b) = (QuestionId::from_question(&P { bits: 0.0f64.to_bits() }), QuestionId::from_question(&P { bits: (-0.0f64).to_bits() }));
    silent("churn", &format!("0.0 == -0.0 numerically but ids equal={}", a == b));
}
