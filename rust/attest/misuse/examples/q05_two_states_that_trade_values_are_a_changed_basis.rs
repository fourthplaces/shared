// EXPECT: RUNTIME
// MISUSE: two state fields given one name ("bound"), their values traded: [1,10] is not [10,1]. Attack m10 / b02.
use misuse::*;
#[derive(Question)] #[question(kind = "q.range.v1", output = bool)]
struct InRange { x: u64, #[question(state)] lo: Versioned<u64>, #[question(state)] hi: Versioned<u64> }
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let who: Attestor<InRange, bool> = Attestor::service(crate_name!(), "in-range", "1")?;
    let q = |lo: u64, hi: u64| -> Result<InRange, IdentityError> { Ok(InRange { x: 5, lo: Versioned::new("bound", "1", lo)?, hi: Versioned::new("bound", "1", hi)? }) };
    let row: Stored<bool> = serde_json::from_str(&serde_json::to_string(&who.record(&q(1, 10)?, Answer::Given(true))?)?)?;
    match row.into_current(&who, &q(10, 1)?) {
        Ok(_) => silent("wrong-answer", "the [1,10] row is current for [10,1]"),
        Err(why) => runtime(&format!("refused: {why}")),
    }
    Ok(())
}
