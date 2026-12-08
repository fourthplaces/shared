// EXPECT: RUNTIME
// MISUSE: the digest is the same whether or not serde_json/preserve_order is enabled in the build graph.
use misuse::*;
fn main() {
    let a = draw().record(&Word::new("x"), Answer::Given(1)).unwrap();
    println!("DIGEST={}", serde_json::to_value(&a).unwrap()["answer_digest"]);
    runtime("digest printed; run_all.sh compares it with and without preserve_order");
}
