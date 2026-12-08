// EXPECT: SILENT poison
// MISUSE: a float answer written as f32 and read as f64 (or the other way). An integer is its value, so a row survives a
//   widening of the answer type; a float is not: 0.1f32 and 0.1f64 are different numbers, and the JSON text "0.1" means the
//   first to one reader and the second to the other. ACCEPTED: loud at read (never a wrong answer); the README says use f64.
use misuse::*;
word_of!(f32);
fn main() {
    let a: Attestor<Word, f32> = Attestor::service(crate_name!(), "f", "1").unwrap();
    let text = serde_json::to_string(&a.record(&Word::new("x"), Answer::Given(0.1f32)).unwrap()).unwrap();
    let same_width = serde_json::from_str::<Stored<f32>>(&text).is_ok();
    let other_width = serde_json::from_str::<Stored<f64>>(&text);
    match other_width {
        Err(e) if same_width => silent("poison", &format!("an f32 row is refused when read as f64: {e}")),
        Ok(_) => runtime("an f32 row reads as f64"),
        Err(_) => silent("poison", "an f32 row did not even read as f32"),
    }
}
