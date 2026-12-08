// EXPECT: COMPILER E0308
// ERR: mismatched types
// MISUSE: a float where a model setting's text goes: a float is not an identity, write it as text you chose.
use misuse::*;
fn main() {
    let _ = Attestor::<Word, u64>::model(crate_name!(), ModelConfig { name: "n", model: "m", prompt: "p", schema: "s", prompt_digest: "d", parameters: &[("temperature", 0.2)] });
}
