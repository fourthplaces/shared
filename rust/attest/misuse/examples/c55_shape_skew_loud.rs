// EXPECT: RUNTIME
// MISUSE: a row whose answer lacks a field the type now requires, or has an unknown variant from a newer writer.
use misuse::*;
#[derive(Serialize, Deserialize)] struct Two { a: u64, b: u64 }
fn main() {
    let w = Word::new("x");
    let d = draw().record(&w, Answer::Given(1)).unwrap();
    let mut j = serde_json::to_value(&d).unwrap();
    j["answer"] = json!({"given": {"a": 1}});
    let missing = serde_json::from_value::<Stored<Two>>(j).is_err();
    let mut k = serde_json::to_value(&len("1").ask(&Word::new("")).unwrap()).unwrap();
    k["answer"] = json!({"from_the_future": {"detail": ""}});
    let unknown = serde_json::from_value::<Stored<u64>>(k).is_err();
    if missing && unknown { runtime("missing field -> Err; unknown answer variant from a newer writer -> Err"); } else { silent("wrong-answer", "accepted"); }
}
