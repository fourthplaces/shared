// RETIRED with the removal of `Attestor::composite` and `AttestorId::step` (gauntlet fix D): a step bump is a new composite: composite and step are gone (see s02_a_vote_is_a_function_over_its_parts_answers).
// EXPECT: RUNTIME
// MISUSE: bump the revision of a step and the composite that names it is a new attestor.
use misuse::*;
fn main() {
    let c = |rev: &str| Attestor::<Word, u64>::composite(origin!(), "pipeline", "1", &[AttestorId::step(origin!(), "parse", rev).unwrap(), AttestorId::step(origin!(), "admit", "1").unwrap()]).unwrap();
    let old = store(&c("1").record(&Word::new("x"), Answer::Given(1)).unwrap());
    if matches!(old.into_current(&c("2"), &Word::new("x")), Err(Rejection::AttestorChanged(_))) { runtime("a step bump is a new composite"); } else { silent("wrong-answer", "served"); }
}
