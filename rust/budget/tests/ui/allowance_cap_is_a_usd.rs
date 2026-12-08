use budget::ledger::{AllowanceKey, CapLedger, Payer};
async fn f<L: CapLedger>(l: &L, p: Payer, k: &AllowanceKey) {
    let _ = l.allowance(p, k, 5).await;
}
fn main() {}
