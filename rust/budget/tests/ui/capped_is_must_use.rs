// Dropping what an attempt returned drops its OutOfMoney and its figure: a hard error.
#![deny(unused_must_use)]
use budget::ledger::{Allowance, CapError, WorkKey};
async fn f(a: &Allowance, k: &WorkKey) -> Result<(), CapError> {
    a.with_work(k, async |_spend| ()).await?;
    Ok(())
}
fn main() {}
