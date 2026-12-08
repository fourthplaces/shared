// EXPECT: RUNTIME
// MISUSE: a prompt loaded with include_str! under two git line-ending settings is one attestor, so paid answers are not re-asked.
use misuse::*;
fn main() {
    let m = |prompt: &'static str| Attestor::<Word, u64>::model(crate_name!(), ModelConfig { name: "n", model: "m-1", prompt, schema: "{}", prompt_digest: "d", parameters: &[] }).unwrap();
    let human = |g: &str| Attestor::<Word, u64>::human(crate_name!(), "p", g).unwrap();
    let lone_cr_differs = m("a\rb\n").id() != m("a\nb\n").id();
    if m("a\r\nb\r\n").id() == m("a\nb\n").id() && human("g\r\n1").id() == human("g\n1").id() && lone_cr_differs { runtime("CRLF and LF are one attestor; a lone CR is not rewritten"); } else { silent("churn", "line endings moved the id"); }
}
