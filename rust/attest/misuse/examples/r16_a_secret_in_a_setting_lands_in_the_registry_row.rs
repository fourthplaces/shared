// EXPECT: SILENT design
// MISUSE: `("api_key", "sk-live-...")` in a model's `parameters`: parameters are identity, identity is meant to be written to a registry row, so the secret is now in a table. ACCEPTED:
//   nothing can tell a secret from a setting without a word list (R48). The README says what parameters are for; a review item.
use misuse::*;
word_of!(bool);
fn main() {
    let m = Attestor::<Word, bool>::model(crate_name!(), ModelConfig { name: "n", model: "m-1", prompt: "p", schema: "{}", prompt_digest: "d", parameters: &[("api_key", "sk-live-1234")] }).unwrap();
    let row = serde_json::to_string(m.identity()).unwrap();
    if row.contains("sk-live-1234") { silent("design", "the secret is in the registry row"); } else { runtime("not in the row"); }
}
