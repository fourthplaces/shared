// `Capped.cap_spent` is a `Spent` (a Sum that says what is open or unknown), never a bare total.
use budget::ledger::{Allowance, WorkKey};
async fn f(a: &Allowance, k: &WorkKey) {
    let c = a.with_work(k, async |_spend| ()).await;
    if let Ok(c) = c {
        let _total: budget::Usd = c.cap_spent;
    }
}
fn main() {}
