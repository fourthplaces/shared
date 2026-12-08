// EXPECT: COMPILER E0597
// ERR: borrowed for `'static`
// MISUSE: interpolating the question into the prompt: 1000 questions would make 1000 attestors, 1000 registry rows, and a currency check that is vacuous (each row is
//   current for the attestor that wrote it). The prompt and the schema are `&'static str` now: a const or an include_str!, with what varies in the question.
use misuse::*;
word_of!(bool);
fn main() {
    let topic = "lake";
    let prompt = format!("Is this about {topic}?");
    let _ = Attestor::<Word, bool>::model(crate_name!(), ModelConfig { name: "n", model: "m-1", prompt: &prompt, schema: "{}", prompt_digest: "d", parameters: &[] });
}
