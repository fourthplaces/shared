// RETIRED with the removal of `Attestor::composite` and `AttestorId::step` (gauntlet fix D): the rule that combines a composite's parts is a version: there is no composite any more; a vote is a function over its parts and its rule is its version (see s02).
// EXPECT: RUNTIME
// MISUSE: majority vote and unanimity over the same parts were one attestor (a composite had no slot for its rule), so changing the rule changed
//   nothing on record. A composite now states a version for its rule. Attack m15 / brk4 (j).
use misuse::*;
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let (a, b) = (len("1"), len("2"));
    let parts = [*a.id(), *b.id()];
    let majority: Attestor<Word, bool> = Attestor::composite(origin!(), "vote", "majority-1", &parts)?;
    let unanimous: Attestor<Word, bool> = Attestor::composite(origin!(), "vote", "unanimous-1", &parts)?;
    let w = Word::new("x");
    let row = store(&majority.record(&w, Answer::Given(true))?);
    match row.into_current(&unanimous, &w) {
        Ok(_) => silent("wrong-answer", "a majority row is current for the unanimous rule"),
        Err(Rejection::AttestorChanged(_)) => runtime("the same parts under another rule are another attestor: AttestorChanged"),
        Err(other) => silent("design", &format!("{other}")),
    }
    Ok(())
}
