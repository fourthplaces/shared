// EXPECT: RUNTIME
// MISUSE: a row tagged with the draft-era tag (nothing was ever stored under it) is refused loudly.
use misuse::*;
fn main() {
    let mut j = serde_json::to_value(&draw().record(&Word::new("x"), Answer::Given(1)).unwrap()).unwrap();
    j["format"] = json!("decisions/2");
    match serde_json::from_value::<Stored<u64>>(j) { Err(e) => runtime(&format!("refused: {e}")), Ok(_) => silent("wrong-answer", "accepted") }
}
