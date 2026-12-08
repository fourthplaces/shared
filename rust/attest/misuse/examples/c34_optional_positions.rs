// EXPECT: RUNTIME
// MISUSE: (was: hand-written `if let Some` collisions) Option fields in two positions cannot collide.
use misuse::*;
#[derive(Question)]
#[question(kind = "m.pair.v1", output = ())]
struct Pair { left: Option<String>, right: Option<String> }
fn main() {
    let a = Pair { left: Some("x".into()), right: None };
    let b = Pair { left: None, right: Some("x".into()) };
    if QuestionId::from_question(&a) == QuestionId::from_question(&b) { silent("wrong-answer", "(Some x, None) and (None, Some x) share a QuestionId"); } else { runtime("distinct ids"); }
}
