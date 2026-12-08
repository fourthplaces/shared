// EXPECT: RUNTIME
// MISUSE: "apple" with a Cyrillic "a" (U+0430) is a second name that prints as the first. UTS #39 "single script" refuses a name that mixes scripts, in a name, a version, a labeller, a setting key and a state name.
use misuse::*;
fn main() {
    let fake = "\u{430}pple";
    let all = [
        Attestor::<Word, u64>::service(crate_name!(), "apple", "1").is_ok(),
        Attestor::<Word, u64>::service(crate_name!(), fake, "1").is_err(),
        Attestor::<Word, u64>::service(crate_name!(), "apple", &format!("v{fake}")).is_err(),
        Attestor::<Word, u64>::human(crate_name!(), &format!("person:{fake}"), "g").is_err(),
        Versioned::new("rules", fake, ()).is_err(),
        Attestor::<Word, u64>::model(crate_name!(), ModelConfig { name: "m", model: "m-1", prompt: "p", schema: "s", prompt_digest: "d", parameters: &[(Box::leak(fake.to_string().into_boxed_str()), "1")] }).is_err(),
    ];
    let why = Attestor::<Word, u64>::service(crate_name!(), fake, "1").err().map(|e| e.to_string()).unwrap_or_default();
    if all.iter().all(|b| *b) && why.contains("mixes scripts") { runtime(&format!("refused everywhere: {why}")) } else { silent("wrong-answer", &format!("{all:?} {why}")) }
}
