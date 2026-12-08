// EXPECT: RUNTIME
// MISUSE: the same function asked with two limits: two questions, so one limit's row cannot serve the other.
use misuse::*;
#[derive(Question)] #[question(kind = "m.gate.v1", output = bool)] struct Gate { word: String, threshold: u64 }
fn long_enough(g: &Gate) -> Answer<bool> { Answer::Given(g.word.len() as u64 >= g.threshold) }
fn main() {
    let f = Function::new(crate_name!(), "long-enough", "1", long_enough).unwrap();
    let q = |t| Gate { word: "short".into(), threshold: t };
    let row = store(&f.ask(&q(1)).unwrap());
    match row.into_current(&f, &q(100)) { Err(Rejection::DifferentQuestion(_)) => runtime("the lax row is DifferentQuestion for the strict question"), _ => silent("wrong-answer", "crossed") }
}
