// EXPECT: RUNTIME
// MISUSE: a prompt "a\r\r\nb" used to be stored as "a\r\nb", which normalises AGAIN to "a\nb" when the registry row is read back and rebuilt: one
//   prompt, two ids. The row's text must rebuild the same id. Attack b06 / L1.
use misuse::*;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[derive(Question)] #[question(kind = "q.q.v1", output = u8)] struct Q(String);
    let build = |prompt: &'static str| Attestor::<Q, u8>::model(crate_name!(), ModelConfig { name: "m", model: "m-1", prompt, schema: "s", prompt_digest: "d", parameters: &[] });
    let first = build("a\r\r\nb")?;
    let row = serde_json::to_value(first.identity())?;
    let stored: &'static str = Box::leak(row["prompt"].as_str().unwrap().to_owned().into_boxed_str());
    let second = build(stored)?;
    if first.id() == second.id() && stored == "a\nb" { runtime("the registry row's text rebuilds the id it came from") } else { silent("churn", &format!("stored text {stored:?}, ids equal: {}", first.id() == second.id())) }
    Ok(())
}
