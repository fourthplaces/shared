// EXPECT: RUNTIME
// MISUSE: an answer nested deeper than serde_json's 128-level reader limit is written and could not be read back, so the door refuses it as permanent.
//   Documented under "What this does not stop". Attack b05_depth.
use misuse::*;
#[derive(Question)] #[question(kind = "q.q.v1", output = serde_json::Value)] struct Q(String);
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let f: Attestor<Q, serde_json::Value> = Attestor::service(crate_name!(), "f", "1")?;
    let nest = |n: usize| (0..n).fold(serde_json::json!(1), |v, _| serde_json::json!([v]));
    let (shallow, deep) = (f.record(&Q("a".into()), Answer::Given(nest(100))), f.record(&Q("b".into()), Answer::Given(nest(140))));
    match (shallow, deep) { (Ok(_), Err(_)) => runtime("100 levels recorded; 140 refused for good"), (s, d) => silent("poison", &format!("shallow ok={} deep ok={}", s.is_ok(), d.is_ok())) }
    Ok(())
}
