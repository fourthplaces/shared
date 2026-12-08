// EXPECT: RUNTIME
// MISUSE: edit the answer in a stored row.
use misuse::*;
fn main() {
    let mut j = serde_json::to_value(&len("1").ask(&Word::new("abc")).unwrap()).unwrap();
    j["answer"] = json!({"given": 999});
    match serde_json::from_value::<Stored<u64>>(j) { Ok(_) => silent("wrong-answer", "edited answer accepted"), Err(e) => runtime(&format!("edited answer refused at read: {e}")) }
}
