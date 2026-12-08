// EXPECT: SILENT wrong-answer
// MISUSE: a function that copies the upstream's attestor id into its answer. The basis compares role and answer digest only (so a new version that
//   says the same thing changes nothing), so the row stays current after the thing it copied has moved. ACCEPTED: do not read `attestor()` or `basis()` in
//   a function (documented on Attestation::attestor). The `detail` of a refusal used to be in this case; it is closed now: see q22b. Attack p9 / brk3.
use misuse::*;
#[derive(Question)] #[question(kind = "q.doc.v1", output = u64)] struct Doc(String);
#[derive(Question)] #[question(kind = "q.note.v1", output = String)] struct Note { about: String, #[question(upstream, about = Doc("d".into()))] up: Attestation<Doc, u64> }
fn note(n: &Note) -> Answer<String> {
    match n.up.given() { Some(_) => Answer::Given(n.up.attestor().to_string()), None => Answer::Declined { detail: "no answer".into() } }
}
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let d = Doc("d".into());
    let (up1, up2): (Attestor<Doc, u64>, Attestor<Doc, u64>) = (Attestor::service(crate_name!(), "up", "1")?, Attestor::service(crate_name!(), "up", "2")?);
    let f = Function::new(crate_name!(), "note", "1", note)?;
    let (a1, a2) = (up1.record(&d, Answer::Given(1))?, up2.record(&d, Answer::Given(1))?);
    let row = f.ask(&Note { about: "x".into(), up: a1 })?;
    let stored: Stored<String> = serde_json::from_str(&serde_json::to_string(&row)?)?;
    let fresh = f.ask(&Note { about: "x".into(), up: a2.clone() })?;
    match stored.into_current(&f, &Note { about: "x".into(), up: a2 }) {
        Ok(cur) if cur.given() != fresh.given() => silent("wrong-answer", &format!("current row says {:?}, a fresh ask says {:?}", cur.given(), fresh.given())),
        Ok(_) => runtime("same"), Err(_) => runtime("refused"),
    }
    Ok(())
}
