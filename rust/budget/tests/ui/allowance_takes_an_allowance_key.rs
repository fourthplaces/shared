// A unit of money is named by an AllowanceKey; an attempt's WorkKey is a different type.
use budget::ledger::{CapLedger, Payer, WorkKey};
use budget::Usd;
async fn f<L: CapLedger>(l: &L, p: Payer, k: &WorkKey) {
    let _ = l.allowance(p, k, Usd::dollars(1)).await;
}
fn main() {}
