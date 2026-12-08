// EXPECT: SILENT design
// MISUSE: placeholder versions. ACCEPTED: a word list of bad versions is a guessing gate (banned).
use misuse::*;
fn nothing(_: &Word) -> Answer<u64> { Answer::Given(1) }
fn main() {
    let bad = ["latest", "dev", "0", "?", "unknown", "main", "HEAD"];
    let ok: Vec<_> = bad.iter().filter(|v| Function::new(crate_name!(), "f", v, nothing).is_ok()).collect();
    silent("design", &format!("placeholder versions accepted: {ok:?}"));
}
