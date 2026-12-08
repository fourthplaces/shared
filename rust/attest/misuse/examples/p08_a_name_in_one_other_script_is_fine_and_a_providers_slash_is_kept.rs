// EXPECT: RUNTIME
// MISUSE: the rule is "one script", not "ASCII": a person's labeller in Han, Cyrillic or Arabic is accepted, with digits and . _ - :. A provider's model identifier has a slash (`vendor/model-2026-06-01`) that an
//   identifier may not hold, so each piece between slashes is checked and the slash is the provider's; a lookalike inside a piece is still refused.
use misuse::*;
fn main() {
    let human = |n: &str| Attestor::<Word, u64>::human(crate_name!(), n, "g").is_ok();
    let model = |m: &'static str| Attestor::<Word, u64>::model(crate_name!(), ModelConfig { name: "m", model: m, prompt: "p", schema: "s", prompt_digest: "d", parameters: &[] }).is_ok();
    let ok = [human("\u{7530}\u{4e2d}:7"), human("\u{43f}\u{440}\u{438}\u{43c}\u{435}\u{440}-2"), human("\u{627}\u{644}\u{639}\u{631}\u{628}\u{64a}\u{629}"), model("anthropic/claude-haiku-4.5")];
    let bad = [model("anthropic/cl\u{430}ude"), model("anthropic//claude"), model("/claude"), model("anthropic/claude "), model("a b")];
    if ok.iter().all(|b| *b) && bad.iter().all(|b| !*b) { runtime("one other script is fine; a provider's slash is kept; a lookalike or a stray slash is refused") } else { silent("design", &format!("{ok:?} {bad:?}")) }
}
