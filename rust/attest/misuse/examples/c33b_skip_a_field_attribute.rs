// EXPECT: COMPILER msg
// ERR: unknown field attribute
// MISUSE: ask the derive to leave a field out of the question.
use misuse::*;
#[derive(Question)]
#[question(kind = "m.order.v1", output = ())]
struct Order { sku: String, #[question(skip)] qty: u64 }
fn main() {}
