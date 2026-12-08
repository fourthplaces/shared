// EXPECT: SILENT spoof
// MISUSE: an LLM answer recorded under `Attestor::human`: the row is kind Human, so any reader rule of "a person beats a model" takes it over the real model's. This is c18 (whoever holds the
//   `Outside` attestor can say anything in its name) with its concrete consequence: it is a policy-bypass, not only a bad label. ACCEPTED, with the review item "no `Attestor::human` outside the code that gets a person's answer".
use misuse::*;
fn main() {
    let person: Attestor<Word, u64> = Attestor::human(origin!(), "operator:7", "g1").unwrap();
    let llm_said = person.record(&Word::new("x"), Answer::Given(7)).unwrap();
    if llm_said.attestor().kind() == AttestorKind::Human { silent("spoof", "a model answer carries the kind Human and wins a person-beats-model rule"); } else { runtime("caught"); }
}
