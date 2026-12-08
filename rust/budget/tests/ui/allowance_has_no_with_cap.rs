// The allowance's method is `with_work`: `with_cap` is the nested cap on a `Spend`, and an
// allowance has no amount to give it.
use budget::ledger::{Allowance, WorkKey};
async fn f(a: &Allowance, key: &WorkKey) {
    let _ = a.with_cap(key, async |_spend| ()).await;
}
fn main() {}
