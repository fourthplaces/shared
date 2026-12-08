// EXPECT: RUNTIME
// MISUSE: a Vec<Claim> where each claim holds its own upstream evidence: the label of claim i is in the id and its evidence was in an unordered set,
//   so ana's and ben's evidence could trade places unseen. Each answer is filed under [i].evidence now. Attack b01c.
use misuse::*;
#[derive(Question)] #[question(kind = "q.doc.v1", output = u64)] struct Doc(String);
#[derive(Question)] #[question(kind = "q.claim.v1", output = ())] struct Claim { who: String, #[question(upstream, about = Doc("a".into()))] evidence: Attestation<Doc, u64> }
#[derive(Question)] #[question(kind = "q.best.v1", output = String)] struct Best { case: String, claims: Vec<Claim> }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let score: Attestor<Doc, u64> = Attestor::service(crate_name!(), "score", "1")?;
    let pick: Attestor<Best, String> = Attestor::service(crate_name!(), "pick", "1")?;
    let da = Doc("a".into());
    let (ea, eb) = (score.record(&da, Answer::Given(9))?, score.record(&da, Answer::Given(1))?);
    let q = |x: &Attestation<Doc, u64>, y: &Attestation<Doc, u64>| Best { case: "c".into(), claims: vec![Claim { who: "ana".into(), evidence: x.clone() }, Claim { who: "ben".into(), evidence: y.clone() }] };
    let row: Stored<String> = serde_json::from_str(&serde_json::to_string(&pick.record(&q(&ea, &eb), Answer::Given("ana".into()))?)?)?;
    match row.into_current(&pick, &q(&eb, &ea)) {
        Ok(_) => silent("wrong-answer", "best=ana is current when ben holds the strong evidence"),
        Err(why) => runtime(&format!("refused: {why}")),
    }
    Ok(())
}
