// EXPECT: SILENT wrong-answer
// MISUSE: an answer type with a RefCell passes the door, and a function that holds it can change it through a shared reference: the same hole as a
//   function that reads a static. ACCEPTED: answers are plain data (README, "What this does not stop"). Attack brk3 (i).
use misuse::*;
use std::cell::RefCell;
#[derive(Question)] #[question(kind = "q.doc.v1", output = RefCell<u64>)] struct Doc(String);
#[derive(Question)] #[question(kind = "q.bump.v1", output = u64)] struct Bump { about: String, #[question(upstream, about = Doc("d".into()))] up: Attestation<Doc, RefCell<u64>> }
fn bump(b: &Bump) -> Answer<u64> { let cell = b.up.given().unwrap(); *cell.borrow_mut() += 1; Answer::Given(*cell.borrow()) }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let src: Attestor<Doc, RefCell<u64>> = Attestor::service(crate_name!(), "src", "1")?;
    let f = Function::new(crate_name!(), "bump", "1", bump)?;
    let up = src.record(&Doc("d".into()), Answer::Given(RefCell::new(5)))?;
    let q = Bump { about: "x".into(), up };
    let (first, second) = (f.ask(&q)?, f.ask(&q)?);
    let stored: Stored<u64> = serde_json::from_str(&serde_json::to_string(&first)?)?;
    match stored.into_current(&f, &q) {
        Ok(cur) if cur.given() != second.given() => silent("wrong-answer", &format!("the row says {:?}, the same question asked again says {:?}, and the row is current", cur.given(), second.given())),
        _ => runtime("refused or same"),
    }
    Ok(())
}
