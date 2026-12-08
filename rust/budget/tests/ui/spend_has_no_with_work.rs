// A `Spend` nests a cap (`with_cap(amount, f)`); `with_work` opens a unit of work under an
// allowance and a `Spend` has no allowance to open it under.
use budget::{Spend, Usd};
async fn f(spend: &Spend) {
    let _ = spend.with_work(Usd::dollars(1), async |_sub| ()).await;
}
fn main() {}
