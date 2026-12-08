// EXPECT: RUNTIME
// MISUSE: an answer holding a HashMap has the same digest in every process.
use misuse::*;
word_of!(HashMap<String, u64>);
use std::collections::HashMap;
fn main() {
    let m: HashMap<String, u64> = (0..50).map(|i| (format!("k{i}"), i)).collect();
    let a: Attestor<Word, HashMap<String, u64>> = Attestor::service(crate_name!(), "m", "1").unwrap();
    let a = a.record(&Word::new("x"), Answer::Given(m)).unwrap();
    let j = serde_json::to_value(&a).unwrap();
    println!("digest a: {}", j["answer_digest"]);
    runtime("stable");
}
