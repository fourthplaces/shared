// EXPECT: RUNTIME
// MISUSE: the answer digest carries its derivation prefix on the wire.
use misuse::*;
fn main() {
    let j = serde_json::to_value(&draw().record(&Word::new("x"), Answer::Given(1)).unwrap()).unwrap();
    if j["answer_digest"].as_str().unwrap().starts_with("an1:") { runtime("tagged"); } else { silent("design", "untagged"); }
}
