// RETIRED with the removal of `Attestor::composite` and `AttestorId::step` (gauntlet fix D): a composite over an unbuilt id: there is no composite constructor any more (see s01).
// EXPECT: SILENT spoof
// MISUSE: a composite over an id nobody built, taken from an unverified stored row. ACCEPTED: the id is a claim; a composite
//   names its parts, it does not verify them.
use misuse::*;
fn main() {
    let row = store(&draw().record(&Word::new("x"), Answer::Given(1)).unwrap());
    let claimed = *row.attestor(); // a claim read from the database
    let p = Attestor::<Word, u64>::composite(origin!(), "pipeline", "1", &[claimed]).unwrap();
    silent("spoof", &format!("composite built over an id from Stored::attestor(): {}", p.id()));
}
