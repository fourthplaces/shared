use budget::*;
struct E;
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }
const P: Price = Price::lit("0.005");
async fn f(s: &Spend, k: ReservationId) {
    let _ = s.pay(P, || async { Ok::<MeteredFailure<u8>, E>(MeteredFailure::new(1, FailCost::unknown())) }).await;
}
fn main() {}
