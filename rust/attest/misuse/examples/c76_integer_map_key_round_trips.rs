// EXPECT: RUNTIME
// MISUSE: an answer with integer map keys reads back.
use misuse::*;
word_of!(BTreeMap<u64, String>);
use std::collections::BTreeMap;
fn main() {
    let m: Attestor<Word, BTreeMap<u64, String>> = Attestor::service(crate_name!(), "m", "1").unwrap();
    let a = m.record(&Word::new("x"), Answer::Given(BTreeMap::from([(1u64, "a".to_string())]))).unwrap();
    let back = serde_json::from_str::<Stored<BTreeMap<u64, String>>>(&serde_json::to_string(&a).unwrap()).ok().and_then(|s| s.into_current(&m, &Word::new("x")).ok());
    match back { Some(_) => runtime("round trips"), None => silent("poison", "write succeeded, read failed") }
}
