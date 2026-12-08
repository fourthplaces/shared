use budget::*;
async fn f(s: &Spend) {
    let _ = s.pay(Usd::dollars(1), || async { Ok::<R, E>(R) }).await;
}
struct R; struct E;
impl Metered for R { type Kind = Repeatable; fn cost(&self) -> CallCost { CallCost::free() } }
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }
fn main() {}
