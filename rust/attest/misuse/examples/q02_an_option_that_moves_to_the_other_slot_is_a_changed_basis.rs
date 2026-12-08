// EXPECT: RUNTIME
// MISUSE: Option<Upstream> in two named fields; the exhibit moves from the claimant's slot to the defendant's. Attack m12 / b01b.
use misuse::*;
#[derive(Question)] #[question(kind = "q.doc.v1", output = String)] struct Doc(String);
#[derive(Question)] #[question(kind = "q.verdict.v1", output = String)]
struct Verdict { case: String, #[question(upstream, about = Doc("exhibit".into()))] for_claimant: Option<Attestation<Doc, String>>, #[question(upstream, about = Doc("exhibit".into()))] for_defendant: Option<Attestation<Doc, String>> }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let ev: Attestor<Doc, String> = Attestor::service(crate_name!(), "evidence", "1")?;
    let judge: Attestor<Verdict, String> = Attestor::service(crate_name!(), "judge", "1")?;
    let d = Doc("exhibit".into());
    let t = ev.record(&d, Answer::Given("signed".into()))?;
    let a = Verdict { case: "c1".into(), for_claimant: Some(t.clone()), for_defendant: None };
    let b = Verdict { case: "c1".into(), for_claimant: None, for_defendant: Some(t.clone()) };
    let row: Stored<String> = serde_json::from_str(&serde_json::to_string(&judge.record(&a, Answer::Given("claimant wins".into()))?)?)?;
    match row.into_current(&judge, &b) {
        Ok(_) => silent("wrong-answer", "'claimant wins' is current when the exhibit is on the defendant's side"),
        Err(why) => { assert!(matches!(why, Rejection::BasisChanged { .. })); runtime(&format!("refused: {why}")) }
    }
    Ok(())
}
