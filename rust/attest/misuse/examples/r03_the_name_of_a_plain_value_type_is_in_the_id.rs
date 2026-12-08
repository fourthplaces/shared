// EXPECT: RUNTIME
// MISUSE: a field changes type from Cents to Dollars (same u64 inside) under one kind: the units changed meaning, the bytes did not. A derived plain value is encoded under its
//   type's name now, so 500 cents and 500 dollars are two questions. (A rename of the type is a new question too: churn, fails safe.)
use misuse::*;
mod before { use misuse::*; #[derive(Encode)] pub struct Cents(pub u64); #[derive(Question)] #[question(kind = "m.price.v1", output = ())] pub struct Q { pub amount: Cents } }
mod after { use misuse::*; #[derive(Encode)] pub struct Dollars(pub u64); #[derive(Question)] #[question(kind = "m.price.v1", output = ())] pub struct Q { pub amount: Dollars } }
fn main() {
    let a = QuestionId::from_question(&before::Q { amount: before::Cents(500) });
    let b = QuestionId::from_question(&after::Q { amount: after::Dollars(500) });
    if a != b { runtime("500 cents and 500 dollars are two questions"); } else { silent("wrong-answer", "units changed under one id"); }
}
