// EXPECT: SILENT design
// MISUSE: a floating model alias, and temperature spelled two ways. ACCEPTED: pinning is the author's job.
use misuse::*;
fn main() {
    let mk = |m: &str, t: &str| Attestor::<Word, u64>::model(crate_name!(), ModelConfig { name: "n", model: m, prompt: "p", schema: "{}", prompt_digest: "d", parameters: &[("temperature", t)] }).unwrap();
    silent("design", &format!("floating alias 'gpt-latest' accepted: {}; temperature \"0\" vs \"0.0\" are different attestors: {}", mk("gpt-latest", "0").identity() == mk("gpt-latest", "0").identity(), mk("m", "0").id() != mk("m", "0.0").id()));
}
