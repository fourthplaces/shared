// EXPECT: RUNTIME
// MISUSE: a Versioned name or version with a trailing space, a newline or a NUL ("2026-10 " is a second version of "2026-10"), and a blank model
//   setting value (almost always a forgotten value), were accepted and made distinct ids. They get the identity rule every other identifier has.
//   Attack m13 / L2.
use misuse::*;
fn main() {
    let state_ok = [("rules", "2026-10 "), ("rules", "2026-10\n"), ("ru\u{0}les", "1"), ("rules", " 2"), ("rules", "")].iter().filter(|(n, v)| Versioned::new(n, *v, ()).is_ok()).count();
    #[derive(Question)] #[question(kind = "q.q.v1", output = u8)] struct Q(String);
    let blank = Attestor::<Q, u8>::model(crate_name!(), ModelConfig { name: "m", model: "m-1", prompt: "p", schema: "s", prompt_digest: "d", parameters: &[("temperature", "")] }).is_ok();
    let fine = Attestor::<Q, u8>::model(crate_name!(), ModelConfig { name: "m", model: "m-1", prompt: "p", schema: "s", prompt_digest: "d", parameters: &[("temperature", "0")] }).is_ok();
    if state_ok == 0 && !blank && fine { runtime("5 untidy states refused, a blank setting refused, a plain one accepted") } else { silent("churn", &format!("state_ok={state_ok} blank_ok={blank} fine={fine}")) }
}
