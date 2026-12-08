// EXPECT: RUNTIME
// MISUSE: a Reader owns its id and identity, so it outlives the Attestor it came from.
use misuse::*;
fn main() {
    let d = draw();
    let q = Word::new("x");
    let row = store(&d.record(&q, Answer::Given(1)).unwrap());
    let reader = Reader::clone(&d);
    drop(d);
    if row.into_current(&reader, &q).is_ok() { runtime("checked after the attestor was dropped"); } else { silent("design", "not current"); }
}
