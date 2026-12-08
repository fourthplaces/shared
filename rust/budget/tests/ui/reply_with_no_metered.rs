use budget::*;
struct Reply; struct E;
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }
const P: Price = Price::lit("0.005");
async fn f(s: &Spend) { let _ = s.pay(P, || async { Ok::<Reply, E>(Reply) }).await; }
fn main() {}
