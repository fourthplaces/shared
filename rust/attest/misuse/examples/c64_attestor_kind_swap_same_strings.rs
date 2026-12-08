// EXPECT: RUNTIME
// MISUSE: a function row read through a service or a person with identical strings is AttestorChanged.
use misuse::*;
fn one(_: &Word) -> Answer<u64> { Answer::Given(1) }
fn main() {
    let w = Word::new("w");
    let f = Function::new(crate_name!(), "x", "1", one).unwrap();
    let s = Attestor::<Word, u64>::service(crate_name!(), "x", "1").unwrap();
    let h = Attestor::<Word, u64>::human(crate_name!(), "x", "1").unwrap();
    let row = store(&f.ask(&w).unwrap());
    if matches!(row.clone().into_current(&s, &w), Err(Rejection::AttestorChanged(_))) && matches!(row.into_current(&h, &w), Err(Rejection::AttestorChanged(_))) { runtime("function row vs service and vs person with identical strings -> AttestorChanged"); } else { silent("spoof", "kinds crossed"); }
}
