// EXPECT: SILENT wrong-answer
// MISUSE: two different function bodies registered under one name and one version: the version is the author's promise, and a
//   promise broken is the one thing nothing here can see. ACCEPTED: bump the version when the behaviour changes.
use misuse::*;
fn double(w: &Word) -> Answer<u64> { Answer::Given(w.0.len() as u64 * 2) }
fn triple(w: &Word) -> Answer<u64> { Answer::Given(w.0.len() as u64 * 3) }
fn main() {
    let (a, b) = (Function::new(crate_name!(), "scale", "1", double).unwrap(), Function::new(crate_name!(), "scale", "1", triple).unwrap());
    let w = Word::new("ab");
    let row = store(&a.ask(&w).unwrap());
    match row.into_current(&b, &w) { Ok(cur) => silent("wrong-answer", &format!("a row from `double` is current for `triple`: {:?} (triple says {:?})", cur.answer(), b.ask(&w).unwrap().answer())), Err(_) => runtime("refused") }
}
