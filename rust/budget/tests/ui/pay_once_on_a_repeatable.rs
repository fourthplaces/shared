use budget::*;
struct Chat; struct E;
impl Metered for Chat { type Kind = Repeatable; fn cost(&self) -> CallCost { CallCost::free() } }
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }
const P: Price = Price::lit("0.005");
async fn f(s: &Spend, k: ReservationId) { let _ = s.pay_once(k, P, || async { Ok::<Chat, E>(Chat) }).await; }
fn main() {}
