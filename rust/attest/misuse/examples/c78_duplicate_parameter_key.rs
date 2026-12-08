// EXPECT: RUNTIME
// MISUSE: two settings of one model with the same key.
use misuse::*;
fn main() {
    let m = Attestor::<Word, u64>::model(crate_name!(), ModelConfig { name: "n", model: "m", prompt: "p", schema: "s", prompt_digest: "d", parameters: &[("temperature", "0"), ("temperature", "1")] });
    match m { Err(e) => runtime(&format!("refused: {e}")), Ok(_) => silent("wrong-answer", "one setting silently overwrote the other") }
}
