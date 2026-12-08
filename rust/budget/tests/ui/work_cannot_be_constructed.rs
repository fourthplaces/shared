// A `Work` comes only from `Allowance::work` or `Work::cap`, and an `Authority` only from the ledger it belongs to: a handle
// made by hand would be a way to buy for work nobody checked.
use budget::ledger::{Authority, Work};

fn forged(authority: Authority) -> Work {
    Work { authority }
}

fn main() {}
