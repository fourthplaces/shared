// EXPECT: RUNTIME
// MISUSE: a severity enum as a field of a question (the first thing a second domain wants; revision 2 refused it and the only way out was a string). Variants are distinct;
//   an unrelated variant added later does not move the id of an old value. The two histories are ONE type in ONE module with and without the variant (feature
//   `medium_variant`): a derived value is written under its module path, so two modules would be two types. run_all.sh runs this twice and compares the HIGH id.
use misuse::*;
#[derive(Encode)] pub enum Sev { Low, #[cfg(feature = "medium_variant")] Medium, High }
#[derive(Question)] #[question(kind = "m.ticket.v1", output = ())] pub struct T { pub sev: Sev }
fn main() {
    let (high, low) = (QuestionId::from_question(&T { sev: Sev::High }).unwrap(), QuestionId::from_question(&T { sev: Sev::Low }).unwrap());
    println!("HIGH={high}");
    if high != low { runtime("variants differ; run_all.sh checks that adding Medium did not move the id of High"); } else { silent("churn", "two variants share an id"); }
}
