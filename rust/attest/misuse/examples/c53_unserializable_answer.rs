// EXPECT: RUNTIME
// MISUSE: an answer whose Serialize errors.
use misuse::*;
word_of!(Bad);
#[derive(PartialEq)]
struct Bad;
impl Serialize for Bad { fn serialize<S: serde::Serializer>(&self, _: S) -> Result<S::Ok, S::Error> { Err(serde::ser::Error::custom("no")) } }
impl<'de> Deserialize<'de> for Bad { fn deserialize<D: serde::Deserializer<'de>>(_: D) -> Result<Self, D::Error> { Ok(Bad) } }
fn main() {
    let b: Attestor<Word, Bad> = Attestor::service(crate_name!(), "bad", "1").unwrap();
    match b.record(&Word::new("x"), Answer::Given(Bad)) { Err(e) => runtime(&format!("refused at the door, no panic: {e}")), Ok(_) => silent("poison", "recorded") }
}
