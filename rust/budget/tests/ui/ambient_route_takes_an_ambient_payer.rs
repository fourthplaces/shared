use budget::ledger::{CancelCheck, Payer};
use budget::pg::PgLedger;
fn f(l: &PgLedger, p: Payer) {
    let _ = l.ambient(p, CancelCheck::never());
}
fn main() {}
