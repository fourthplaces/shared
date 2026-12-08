// EXPECT: RUNTIME
// MISUSE: reordering the fields of an answer struct does not move its digest.
use misuse::*;
// One question per answer type: a question names its answer type.
mod one { use misuse::*; #[derive(Serialize, Deserialize, Clone, PartialEq)] pub struct A { pub x: u64, pub y: String } word_of!(A); }
mod two { use misuse::*; #[derive(Serialize, Deserialize, Clone, PartialEq)] pub struct A { pub y: String, pub x: u64 } word_of!(A); }
fn main() {
    let m1: Attestor<one::Word, one::A> = Attestor::service(crate_name!(), "m", "1").unwrap();
    let m2: Attestor<two::Word, two::A> = Attestor::service(crate_name!(), "m", "1").unwrap();
    let a = m1.record(&one::Word::new("x"), Answer::Given(one::A { x: 1, y: "s".into() })).unwrap();
    let b = m2.record(&two::Word::new("x"), Answer::Given(two::A { y: "s".into(), x: 1 })).unwrap();
    let (ja, jb) = (serde_json::to_value(&a).unwrap(), serde_json::to_value(&b).unwrap());
    if ja["answer_digest"] == jb["answer_digest"] { runtime("stable"); } else { silent("churn", "digest moved with field order"); }
}
