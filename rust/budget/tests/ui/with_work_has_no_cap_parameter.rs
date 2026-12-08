// The allowance bounds an attempt: `with_work` takes a key and a closure, no number.
use budget::ledger::{Allowance, WorkKey};
use budget::Usd;
async fn f(a: &Allowance, key: &WorkKey) {
    let _ = a.with_work(key, Usd::dollars(5), async |_spend| ()).await;
}
fn main() {}
