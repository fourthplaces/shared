use budget::ledger::{AllowanceKey, AmbientPayer, CapLedger};
use budget::Usd;
async fn f<L: CapLedger>(l: &L, p: AmbientPayer, k: &AllowanceKey) {
    let _ = l.allowance(p, k, Usd::dollars(1)).await;
}
fn main() {}
