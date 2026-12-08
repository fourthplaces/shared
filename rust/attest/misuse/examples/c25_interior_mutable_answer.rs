// EXPECT: RUNTIME
// MISUSE: an answer type with interior mutability, mutated behind &Attestation after minting.
use misuse::*;
word_of!(Cellular);
use std::cell::Cell;
#[derive(Serialize, Deserialize, PartialEq)]
struct Cellular(Cell<u64>);
fn main() {
    let c: Attestor<Word, Cellular> = Attestor::service(crate_name!(), "cell", "1").unwrap();
    let a = c.record(&Word::new("x"), Answer::Given(Cellular(Cell::new(1)))).unwrap();
    if let Answer::Given(c) = a.answer() { c.0.set(2); }
    let text = serde_json::to_string(&a).unwrap();
    match serde_json::from_str::<Stored<Cellular>>(&text) {
        Ok(_) => silent("wrong-answer", "mutated answer written and read back as valid"),
        Err(e) => runtime(&format!("the written row is refused at read: {e}")),
    }
}
