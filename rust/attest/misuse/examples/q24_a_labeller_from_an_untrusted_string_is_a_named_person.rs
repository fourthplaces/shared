// EXPECT: SILENT spoof
// MISUSE: `Attestor::human` takes the labeller as a plain &str (people come from a table), so a request-supplied string becomes "operator:1" and the
//   real operator's reader accepts the row. ACCEPTED: build a human attestor only in the code that has authenticated a person (README). Attack m19.
use misuse::*;
#[derive(Question)] #[question(kind = "q.q.v1", output = bool)] struct Q(String);
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let real: Attestor<Q, bool> = Attestor::human(crate_name!(), "operator:1", "g1")?;
    let from_request = String::from("operator:1");
    let forged: Attestor<Q, bool> = Attestor::human(crate_name!(), &from_request, "g1")?;
    let row: Stored<bool> = serde_json::from_str(&serde_json::to_string(&forged.record(&Q("x".into()), Answer::Given(true))?)?)?;
    match row.into_current(&real, &Q("x".into())) { Ok(_) => silent("spoof", "a string from a request is the real operator to the real operator's reader"), Err(_) => runtime("refused") }
    Ok(())
}
