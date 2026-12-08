// EXPECT: RUNTIME
// MISUSE: Answer<Option<Option<u64>>>: Given(Some(None)) is written as null and reads back as None. Revision 2 wrote it, then refused every read (a poison row). Refused at write now.
use misuse::*;
word_of!(Option<Option<u64>>);
fn main() {
    let a: Attestor<Word, Option<Option<u64>>> = Attestor::service(crate_name!(), "nested", "1").unwrap();
    let refused = a.record(&Word::new("x"), Answer::Given(Some(None))).is_err();
    let fine = a.record(&Word::new("x"), Answer::Given(Some(Some(3)))).is_ok() && a.record(&Word::new("x"), Answer::Given(None)).is_ok();
    if refused && fine { runtime("Some(None) refused; Some(Some(3)) and None recorded"); } else { silent("poison", "Some(None) recorded"); }
}
