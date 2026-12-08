// EXPECT: RUNTIME
// MISUSE: the answer type's integer width and sign are not part of the digest: a row written as u32 reads under i64 and u128.
use misuse::*;
word_of!(u32);
fn main() {
    let a: Attestor<Word, u32> = Attestor::service(crate_name!(), "n", "1").unwrap();
    let text = serde_json::to_string(&a.record(&Word::new("x"), Answer::Given(5)).unwrap()).unwrap();
    let wide = serde_json::from_str::<Stored<u128>>(&text).is_ok();
    let signed = serde_json::from_str::<Stored<i64>>(&text).is_ok();
    if wide && signed { runtime("a u32 row reads as u128 and as i64"); } else { silent("poison", "the Rust width moved the digest"); }
}
