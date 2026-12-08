use budget::*;
struct R; struct E;
impl Metered for R { type Kind = Repeatable; fn cost(&self) -> CallCost { CallCost::free() } }
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }
const P: Price = Price::lit("0.005");
async fn f(s: &Spend) { let _ = s.pay(P, std::future::ready(Ok::<R, E>(R))).await; }
fn main() {}
