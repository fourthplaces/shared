use budget::*;
struct Reply; struct E;
impl Metered for Reply { fn cost(&self) -> CallCost { CallCost::free() } }
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }
const P: Price = Price::lit("0.005");
async fn f(s: &Spend, k: ReservationId) {
    let _ = s.pay(P, || async { Ok::<Reply, E>(Reply) }).await;
    let _ = s.pay_once(k, P, || async { Ok::<Reply, E>(Reply) }).await;
}
fn main() {}
