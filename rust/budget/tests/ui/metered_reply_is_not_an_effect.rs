use budget::*;
struct E;
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }
const P: Price = Price::lit("0.005");
async fn f(s: &Spend, k: ReservationId) {
    let _ = s.pay_once(k, P, || async { Ok::<MeteredReply<u8>, E>(MeteredReply::new(1, CallCost::free())) }).await;
}
fn main() {}
