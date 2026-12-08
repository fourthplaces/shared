// EXPECT: RUNTIME
// MISUSE: (was: SILENT churn, a field changed from u64 to i64 without a kind bump orphaned every row) An integer is its value:
//   a u8, a u32, an i64 and a u128 field holding 5 are one question, so the change orphans nothing.
use misuse::*;
mod a { use misuse::*; #[derive(Question)] #[question(kind = "m.n.v1", output = ())] pub struct N { pub n: u64 } }
mod b { use misuse::*; #[derive(Question)] #[question(kind = "m.n.v1", output = ())] pub struct N { pub n: i64 } }
mod c { use misuse::*; #[derive(Question)] #[question(kind = "m.n.v1", output = ())] pub struct N { pub n: u8 } }
mod d { use misuse::*; #[derive(Question)] #[question(kind = "m.n.v1", output = ())] pub struct N { pub n: u128 } }
fn main() {
    let same = [QuestionId::from_question(&b::N { n: 5 }), QuestionId::from_question(&c::N { n: 5 }), QuestionId::from_question(&d::N { n: 5 })].iter().all(|i| *i == QuestionId::from_question(&a::N { n: 5 }));
    let negative_differs = QuestionId::from_question(&b::N { n: -5 }) != QuestionId::from_question(&a::N { n: 5 });
    if same && negative_differs { runtime("5 is one id under u64, i64, u8 and u128; -5 is another"); } else { silent("churn", "an integer's Rust type moved its id"); }
}
