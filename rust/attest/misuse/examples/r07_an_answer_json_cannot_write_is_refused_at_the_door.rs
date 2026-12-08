// EXPECT: RUNTIME
// MISUSE: an answer type the crate's own encoder accepts and JSON cannot write (a map with tuple keys). Revision 2: the attestation was minted (paid for),
//   then to_string failed: it contradicted "a row you paid for is always a row you can open". The door checks the format the rows are kept in.
use misuse::*;
word_of!(BTreeMap<(u8, u8), u8>);
use std::collections::BTreeMap;
fn main() {
    let a: Attestor<Word, BTreeMap<(u8, u8), u8>> = Attestor::service(crate_name!(), "grid", "1").unwrap();
    let grid: BTreeMap<(u8, u8), u8> = [((1, 2), 3)].into();
    match a.record(&Word::new("x"), Answer::Given(grid)) {
        Err(e) => runtime(&format!("refused at the door: {e}")),
        Ok(m) => match serde_json::to_string(&m) { Ok(_) => runtime("written"), Err(_) => silent("poison", "minted, then unwritable") },
    }
}
