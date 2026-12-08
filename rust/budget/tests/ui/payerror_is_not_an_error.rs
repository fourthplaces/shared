use budget::*;
struct R; struct E;
impl Metered for R { type Kind = Repeatable; fn cost(&self) -> CallCost { CallCost::free() } }
impl MeteredErr for E { fn cost(&self) -> FailCost { FailCost::unknown() } }
impl std::fmt::Debug for E { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { Ok(()) } }
const P: Price = Price::lit("0.005");
async fn f(s: &Spend) -> Result<(), Box<dyn std::error::Error>> {
    s.pay(P, || async { Ok::<R, E>(R) }).await?;
    Ok(())
}
fn main() {}
