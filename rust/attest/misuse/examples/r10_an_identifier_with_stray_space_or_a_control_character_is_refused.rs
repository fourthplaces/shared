// EXPECT: RUNTIME
// MISUSE: a model name of "Triage " or "a\nb": whitespace and case made distinct roles for what was meant to be one, so the same intended role churned. An identifier holds only identifier characters (UAX #31 / UTS #39), so a space or a control character is refused, naming it; free text (prompt, schema, guidelines) is not touched.
use misuse::*;
word_of!(bool);
fn main() {
    let name = |n: &'static str| Attestor::<Word, bool>::model(crate_name!(), ModelConfig { name: n, model: "m-1", prompt: "p\n", schema: "{}", prompt_digest: "d", parameters: &[] });
    let bad = [name("Triage "), name(" Triage"), name("a\nb")].iter().filter(|r| r.as_ref().err().is_some_and(|e| e.to_string().contains("which an identifier cannot hold"))).count();
    let model_id_bad = Attestor::<Word, bool>::model(crate_name!(), ModelConfig { name: "n", model: "m-1 ", prompt: "p", schema: "{}", prompt_digest: "d", parameters: &[] }).is_err();
    if bad == 3 && model_id_bad && name("Triage").is_ok() { runtime("3 of 3 untidy names refused, a model id with a trailing space refused, a prompt ending in a newline accepted"); } else { silent("churn", "an untidy name was accepted"); }
}
