// EXPECT: RUNTIME
// MISUSE: an identity part that is empty or only spaces, in every constructor.
use misuse::*;
word_of!(u8);
fn one(_: &Word) -> Answer<u8> { Answer::Given(1) }
fn main() {
    let m = |name, model, prompt, schema| Attestor::<Word, u8>::model(crate_name!(), ModelConfig { name, model, prompt, schema, prompt_digest: "d", parameters: &[] }).is_err();
    let all = [
        Function::new(crate_name!(), "", "1", one).is_err(),
        Function::new(crate_name!(), "f", " ", one).is_err(),
        m("", "m", "p", "s"), m("n", "", "p", "s"), m("n", "m", " ", "s"), m("n", "m", "p", ""),
        Attestor::<Word, u8>::human(crate_name!(), "", "g").is_err(),
        Attestor::<Word, u8>::human(crate_name!(), "p", "").is_err(),
        Attestor::<Word, u8>::service(crate_name!(), "", "1").is_err(),
    ];
    if all.iter().all(|b| *b) { runtime(&format!("all {} blank-part identities refused by their constructors", all.len())); } else { silent("design", &format!("a blank part was accepted: {all:?}")); }
}
