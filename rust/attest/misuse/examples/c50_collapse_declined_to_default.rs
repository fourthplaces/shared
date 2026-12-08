// EXPECT: SILENT wrong-answer
// MISUSE: turn a Declined into 0 with unwrap_or_default. ACCEPTED: no type-level cure; `given()` returns Option so the compiler
//   at least makes you write the collapse.
use misuse::*;
fn main() {
    let a = len("1").ask(&Word::new("")).unwrap();
    let n = a.given().copied().unwrap_or_default();
    silent("wrong-answer", &format!("Declined collapsed to {n} in user code"));
}
