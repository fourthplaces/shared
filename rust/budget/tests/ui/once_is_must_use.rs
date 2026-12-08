#![deny(unused_must_use)]
use budget::*;
struct S; struct E;
impl Metered for S { type Kind = Effect; fn cost(&self) -> CallCost { CallCost::free() } }
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }
const P: Price = Price::lit("0.005");
async fn f(s: &Spend, k: ReservationId) {
    let _ = s.pay_once(k, P, || async { Ok::<S, E>(S) }).await.map(|_once| ());
    s.pay_once(k, P, || async { Ok::<S, E>(S) }).await.ok().map(|once| { once; });
}
fn main() {}
