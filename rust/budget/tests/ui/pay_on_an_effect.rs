use budget::*;
struct Sms; struct E;
impl Metered for Sms { type Kind = Effect; fn cost(&self) -> CallCost { CallCost::free() } }
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }
const P: Price = Price::lit("0.005");
async fn f(s: &Spend) { let _ = s.pay(P, || async { Ok::<Sms, E>(Sms) }).await; }
fn main() {}
