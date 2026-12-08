// EXPECT: RUNTIME
// MISUSE: every field of a derived question is in the id: change any one and the id changes.
use misuse::*;
#[derive(Question)]
#[question(kind = "m.order.v1", output = ())]
struct Order { sku: String, qty: u64, note: Option<String> }
fn main() {
    let base = Order { sku: "a".into(), qty: 1, note: None };
    let ids = [
        QuestionId::from_question(&Order { sku: "b".into(), qty: 1, note: None }),
        QuestionId::from_question(&Order { sku: "a".into(), qty: 2, note: None }),
        QuestionId::from_question(&Order { sku: "a".into(), qty: 1, note: Some(String::new()) }),
    ];
    let b = QuestionId::from_question(&base);
    if ids.iter().all(|i| *i != b) { runtime("a change to any field changes the question id"); } else { silent("wrong-answer", "a field was not in the id"); }
}
