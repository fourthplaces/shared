// EXPECT: COMPILER E0063
// ERR: missing field
// MISUSE: a ModelConfig with no schema.
use misuse::*;
fn main() { let _ = Attestor::<Word, u64>::model(crate_name!(), ModelConfig { name: "n", model: "m", prompt: "p", prompt_digest: "d", parameters: &[] }); }
