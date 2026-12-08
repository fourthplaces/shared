// EXPECT: RUNTIME
// MISUSE: Vec<Upstream> is a pipeline: [a, b], [b, a], [a, a, b] are three different bases (the same id). Attack m11 / b02 / brk1.
use misuse::*;
#[derive(Question)] #[question(kind = "q.step.v1", output = String)] struct Step(String);
#[derive(Question)] #[question(kind = "q.compose.v1", output = String)] struct Compose { label: String, #[question(upstream, about = vec![Step("s".into()), Step("s".into())])] first_to_last: Vec<Attestation<Step, String>> }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let s: Attestor<Step, String> = Attestor::service(crate_name!(), "step", "1")?;
    let c: Attestor<Compose, String> = Attestor::service(crate_name!(), "compose", "1")?;
    let a = Step("s".into());
    let (ta, tb) = (s.record(&a, Answer::Given("A".into()))?, s.record(&a, Answer::Given("B".into()))?);
    let (ua, ub) = (|| -> Result<_, std::convert::Infallible> { Ok(ta.clone()) }, || -> Result<_, std::convert::Infallible> { Ok(tb.clone()) });
    let mk = |v: Vec<Attestation<Step, String>>| Compose { label: "x".into(), first_to_last: v };
    let row: Stored<String> = serde_json::from_str(&serde_json::to_string(&c.record(&mk(vec![ua()?, ub()?]), Answer::Given("A then B".into()))?)?)?;
    let mut current = Vec::new();
    for (name, other) in [("reversed", vec![ub()?, ua()?]), ("repeated", vec![ua()?, ua()?, ub()?]), ("shorter", vec![ua()?])] {
        if row.clone().into_current(&c, &mk(other)).is_ok() { current.push(name); }
    }
    if current.is_empty() && row.into_current(&c, &mk(vec![ua()?, ub()?])).is_ok() { runtime("reversed, repeated and shorter pipelines are all refused; the same one is current") }
    else { silent("wrong-answer", &format!("'A then B' is current for: {current:?}")) }
    Ok(())
}
