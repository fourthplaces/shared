// EXPECT: RUNTIME
// MISUSE: with `serde_json/arbitrary_precision` on anywhere in the build graph, a Number serializes as a private one-field struct, which was digested as a
//   map: every serde_json::Value answer's digest moved with a feature some other crate turned on. run_all.sh runs this twice, with and without the
//   feature, and compares the lines. Attack b03 / b05_serde_json_feature_flips_digest.
use misuse::*;
word_of!(serde_json::Value);
fn main() {
    for (i, v) in [json!(5), json!(-5), json!(1.5), json!(0.1), json!(1e300), json!({"n": [1, 2.5, {"k": 18446744073709551615u64}]})].into_iter().enumerate() {
        let d = Attestor::<Word, serde_json::Value>::service(crate_name!(), "j", "1").unwrap().record(&Word::new("x"), Answer::Given(v)).unwrap();
        println!("NUMBER{i}={}", serde_json::to_value(&d).unwrap()["answer_digest"]);
    }
    runtime("digests printed; run_all.sh compares them with and without arbitrary_precision");
}
