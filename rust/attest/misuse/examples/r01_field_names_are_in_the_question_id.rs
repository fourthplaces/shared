// EXPECT: RUNTIME
// MISUSE: one type edited over time (the modules stand for commits) without bumping the kind: the fields are swapped, or renamed in place.
//   Revision 2 encoded fields by position, so a swap of meaning kept every id (the old row answered the opposite question) and a rename was invisible. The
//   names are in the id now: all three are different questions (churn on a pure rename, which fails safe, never a wrong answer).
use misuse::*;
mod v1 { use misuse::*; #[derive(Question)] #[question(kind = "m.move.v1", output = ())] pub struct M { pub from: String, pub to: String } }
mod v2 { use misuse::*; #[derive(Question)] #[question(kind = "m.move.v1", output = ())] pub struct M { pub to: String, pub from: String } }
mod v3 { use misuse::*; #[derive(Question)] #[question(kind = "m.move.v1", output = ())] pub struct M { pub source: String, pub target: String } }
fn main() {
    let s = |x: &str| x.to_string();
    let a = QuestionId::from_question(&v1::M { from: s("paris"), to: s("rome") });
    let swapped = QuestionId::from_question(&v2::M { to: s("paris"), from: s("rome") });
    let same_meaning = QuestionId::from_question(&v2::M { from: s("paris"), to: s("rome") });
    let renamed = QuestionId::from_question(&v3::M { source: s("paris"), target: s("rome") });
    if a != swapped && a == same_meaning && a != renamed { runtime("a swap of meaning moves the id; reordering with the same meaning does not"); } else { silent("wrong-answer", "a field swap kept the id"); }
}
