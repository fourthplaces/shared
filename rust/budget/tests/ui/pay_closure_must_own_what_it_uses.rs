use budget::*;
struct R; struct E;
impl Metered for R { type Kind = Repeatable; fn cost(&self) -> CallCost { CallCost::free() } }
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }
const P: Price = Price::lit("0.005");
async fn f(s: &Spend) {
    let request = String::from("borrowed");
    let _ = s.pay(P, || async { let _ = &request; Ok::<R, E>(R) }).await;
}
fn main() {}
