// EXPECT: RUNTIME
// MISUSE: a derived Question held inside Versioned<T>. Versioned::new used to encode it into a throwaway buffer and drop its basis, so a row
//   resting on score=1 stayed current for score=2. Attack m02 / b03 / b02_versioned_drops_basis.
use misuse::*;
#[derive(Question)] #[question(kind = "q.doc.v1", output = u64)] struct Doc(String);
#[derive(Question)] #[question(kind = "q.inner.v1", output = ())]
struct Inner { name: String, #[question(upstream, about = Doc("d".into()))] up: Attestation<Doc, u64> }
#[derive(Question)] #[question(kind = "q.outer.v1", output = bool)]
struct Outer { q: String, #[question(state)] cfg: Versioned<Inner> }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let score: Attestor<Doc, u64> = Attestor::service(crate_name!(), "score", "1")?;
    let who: Attestor<Outer, bool> = Attestor::service(crate_name!(), "outer", "1")?;
    let d = Doc("d".into());
    let (u1, u2) = (score.record(&d, Answer::Given(1))?, score.record(&d, Answer::Given(2))?);
    let mk = |u: &Attestation<Doc, u64>| -> Result<Outer, Box<dyn std::error::Error>> {
        Ok(Outer { q: "x".into(), cfg: Versioned::new("cfg", "1", Inner { name: "n".into(), up: u.clone() })? })
    };
    let row = who.record(&mk(&u1)?, Answer::Given(true))?;
    let recorded = row.basis().upstreams().len();
    let stored: Stored<bool> = serde_json::from_str(&serde_json::to_string(&row)?)?;
    match stored.into_current(&who, &mk(&u2)?) {
        Ok(_) => silent("wrong-answer", "a row resting on score=1 is current for score=2"),
        Err(why) => { assert_eq!(recorded, 1); runtime(&format!("the basis holds {recorded} upstream and the row is refused: {why}")) }
    }
    Ok(())
}
