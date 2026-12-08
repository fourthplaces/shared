// EXPECT: RUNTIME
// MISUSE: user::Id and org::Id, one bare type name in two modules, each holding 7. A derived value is written under its module path and
//   its name, so the questions are two. Attack m05 / p3 / b04 / b06.
use misuse::*;
mod user { #[derive(attest::Encode)] pub struct Id { pub n: u64 } }
mod org  { #[derive(attest::Encode)] pub struct Id { pub n: u64 } }
#[derive(Question)] #[question(kind = "q.can-edit.v1", output = ())] struct CanEdit<T: Encode> { who: T }
fn main() {
    let (u, o) = (QuestionId::from_question(&CanEdit { who: user::Id { n: 7 } }), QuestionId::from_question(&CanEdit { who: org::Id { n: 7 } }));
    if u == o { silent("wrong-answer", "CanEdit<user::Id(7)> and CanEdit<org::Id(7)> are one question") } else { runtime("two questions") }
}
