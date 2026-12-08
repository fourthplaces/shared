// EXPECT: RUNTIME
// MISUSE: an answer enum marked #[serde(untagged)]: Label::Place("Ada") is written as "Ada" and reads back as Label::Person("Ada"). Revision 2 digested it with
//   serde, which never sees the variant, so the row read back current and said something else. The round trip at the door compares the value read back with the
//   value given and refuses the write.
use misuse::*;
word_of!(Label);
#[derive(Serialize, Deserialize, PartialEq)] #[serde(untagged)] enum Label { Person(String), Place(String) }
fn main() {
    let a: Attestor<Word, Label> = Attestor::service(crate_name!(), "label", "1").unwrap();
    match a.record(&Word::new("x"), Answer::Given(Label::Place("Ada".into()))) {
        Err(e) => runtime(&format!("refused at the door: {e}")),
        Ok(_) => silent("wrong-answer", "Place written, Person read back"),
    }
}
