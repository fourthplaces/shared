// An epoch (an i64) is not a WorkKey: there is no epoch anywhere in the API.
use budget::ledger::Allowance;
async fn f(a: &Allowance) {
    let _ = a.with_work(7i64, async |_spend| ()).await;
}
fn main() {}
