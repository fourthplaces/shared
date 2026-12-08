// EXPECT: RUNTIME
// MISUSE: `#[serde(skip)]` on a field of an answer type. Serde never offers the field to the digest, the writer or the reader, so revision 2 digested two answers that differ only in it as one, and the
//   row read back with the field reset to its default, current. The door's round trip compares the value read back with the value given (`A: PartialEq`), and the field is not the same, so the write is refused.
//   Not seen: a hand-written PartialEq that ignores the field.
use misuse::*;
word_of!(Said);
#[derive(Serialize, Deserialize, PartialEq, Debug)] struct Said { yes: bool, #[serde(skip)] why: String }
fn main() {
    let a: Attestor<Word, Said> = Attestor::service(crate_name!(), "said", "1").unwrap();
    match a.record(&Word::new("x"), Answer::Given(Said { yes: true, why: "because".into() })) {
        Err(e) => runtime(&format!("refused at the door: {e}")),
        Ok(_) => silent("wrong-answer", "the skipped `why` was dropped, and the row is current"),
    }
}
