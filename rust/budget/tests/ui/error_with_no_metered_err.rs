use budget::*;
struct Reply; struct E;
impl Metered for Reply { type Kind = Repeatable; fn cost(&self) -> CallCost { CallCost::free() } }
const P: Price = Price::lit("0.005");
async fn f(s: &Spend) { let _ = s.pay(P, || async { Ok::<Reply, E>(Reply) }).await; }
fn main() {}
