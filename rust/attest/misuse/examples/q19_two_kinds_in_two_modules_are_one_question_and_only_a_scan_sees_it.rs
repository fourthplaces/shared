// EXPECT: SILENT wrong-answer
// MISUSE: one kind, one field shape, two modules (or two crates): one QuestionId, so a row for the claim is current for the payout, and a person's
//   answer (an attestor id does not name a question type) crosses over. ACCEPTED, because Rust cannot see it from inside one question type:
//   the duplicate const the derive writes only catches one module. A kind is written once, starting with its owner's name, and a
//   reviewer reads a new kind against the tree: nothing scans for it (no caller keys rows by id, a storing crate keys by typed columns, one table per question).
//   Attack p1 / p2 / m05 / b08.
use misuse::*;
mod claims { #[derive(attest::Question)] #[question(kind = "q.thing.v1", output = bool)] pub struct Claim { pub id: String } }
mod payouts { #[derive(attest::Question)] #[question(kind = "q.thing.v1", output = bool)] pub struct Payout { pub id: String } }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let jo: Attestor<claims::Claim, bool> = Attestor::human(crate_name!(), "jo", "g1")?;
    let jo_for_payouts: Attestor<payouts::Payout, bool> = Attestor::human(crate_name!(), "jo", "g1")?;
    let said = jo.record(&claims::Claim { id: "c-1".into() }, Answer::Given(true))?;
    let row: Stored<bool> = serde_json::from_str(&serde_json::to_string(&said)?)?;
    match row.into_current(&jo_for_payouts, &payouts::Payout { id: "c-1".into() }) {
        Ok(_) => silent("wrong-answer", "Jo's answer about a Claim is current for a Payout of the same shape"),
        Err(_) => runtime("refused"),
    }
    Ok(())
}
