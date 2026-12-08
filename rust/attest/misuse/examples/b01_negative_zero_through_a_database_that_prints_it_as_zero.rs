// EXPECT: RUNTIME
// MISUSE: Postgres jsonb returns `-0.0` as `0.0`; the digest of the row it stored must survive that.
use misuse::*;
word_of!(f64);
fn main() {
    let a: Attestor<Word, f64> = Attestor::service(crate_name!(), "f", "1").unwrap();
    let made = a.record(&Word::new("x"), Answer::Given(-0.0)).unwrap();
    let text = serde_json::to_string(&made).unwrap();
    let as_jsonb = text.replace("\"given\":-0.0", "\"given\":0.0");
    assert_ne!(text, as_jsonb);
    match serde_json::from_str::<Stored<f64>>(&as_jsonb) {
        Ok(s) => if s.into_current(&a, &Word::new("x")).is_ok() { runtime("read back as 0.0 and still current") } else { silent("poison", "read back but not current") },
        Err(_) => silent("poison", "refused after the round trip"),
    }
}
