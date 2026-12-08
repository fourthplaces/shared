// EXPECT: RUNTIME
// MISUSE: read a different value from outside but keep the version label ("t1"). The version is a label; the value's digest is
//   compared too, so the row is BasisChanged, not served.
use misuse::*;
#[derive(Question)] #[question(kind = "m.read.v1", output = bool)] struct Read { word: String, #[question(state)] table: Versioned<Vec<String>> }
fn main() {
    let r: Attestor<Read, bool> = Attestor::service(crate_name!(), "r", "1").unwrap();
    let q = |rows: &[&str]| Read { word: "x".into(), table: Versioned::new("table", "t1", rows.iter().map(|s| s.to_string()).collect()).unwrap() };
    let row = store(&r.record(&q(&["a"]), Answer::Given(true)).unwrap());
    match row.into_current(&r, &q(&["a", "b"])) { Err(Rejection::BasisChanged { .. }) => runtime("BasisChanged: same label, different value"), _ => silent("wrong-answer", "served the row read from a different table") }
}
