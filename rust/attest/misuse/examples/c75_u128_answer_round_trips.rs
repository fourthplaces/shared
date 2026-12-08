// EXPECT: RUNTIME
// MISUSE: a u128 answer reads back.
use misuse::*;
word_of!(u128);
fn main() {
    let b: Attestor<Word, u128> = Attestor::service(crate_name!(), "big", "1").unwrap();
    let a = b.record(&Word::new("x"), Answer::Given(u128::MAX)).unwrap();
    let back = serde_json::from_str::<Stored<u128>>(&serde_json::to_string(&a).unwrap()).ok().and_then(|s| s.into_current(&b, &Word::new("x")).ok());
    match back { Some(_) => runtime("round trips"), None => silent("poison", "write succeeded, read failed") }
}
