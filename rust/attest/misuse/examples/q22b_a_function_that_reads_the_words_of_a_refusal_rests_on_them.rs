// EXPECT: RUNTIME
// MISUSE: a function that branches on the `detail` text of a not-given upstream (the gauntlet's ticket router: "close as spam" or "escalate"). The
//   digest of an answer leaves the words out, so the row used to stay current after the refusal was reworded and the function would now answer the
//   other way. A link to a refusal now remembers its words, so the reworded refusal is a changed basis. Gauntlet bug C (d3_tickets).
use misuse::*;
#[derive(Question)] #[question(kind = "q.doc.v1", output = u64)] struct Doc(String);
#[derive(Question)] #[question(kind = "q.route.v1", output = String)] struct Route { ticket: String, #[question(upstream, about = Doc("d".into()))] said: Attestation<Doc, u64> }
fn route(r: &Route) -> Answer<String> {
    match r.said.answer() {
        Answer::Declined { detail } if detail.contains("spam") => Answer::Given("close as spam".into()),
        _ => Answer::Given("escalate to a human".into()),
    }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let d = Doc("d".into());
    let model: Attestor<Doc, u64> = Attestor::service(crate_name!(), "model", "1")?;
    let f = Function::new(crate_name!(), "route", "1", route)?;
    let refused = |why: &str| model.record(&d, Answer::Declined { detail: why.into() });
    let (spam, angry) = (refused("looks like spam")?, refused("customer is angry and confused")?);
    assert_eq!(spam.answer_digest(), angry.answer_digest(), "the digest still ignores the words");
    let stored: Stored<String> = serde_json::from_str(&serde_json::to_string(&f.ask(&Route { ticket: "t".into(), said: spam })?)?)?;
    let fresh = f.ask(&Route { ticket: "t".into(), said: angry.clone() })?;
    match stored.into_current(&f, &Route { ticket: "t".into(), said: angry }) {
        Ok(cur) if cur.given() != fresh.given() => silent("wrong-answer", &format!("current row says {:?}, a fresh ask says {:?}", cur.given(), fresh.given())),
        Ok(_) => runtime("same"),
        Err(Rejection::BasisChanged { .. }) => runtime("a reworded refusal is a changed basis: BasisChanged"),
        Err(other) => silent("design", &format!("{other}")),
    }
    Ok(())
}
