// EXPECT: COMPILER E0599
// ERR: named `new`
// MISUSE: CrateName::new("x").
use misuse::*;
fn main() { let _ = CrateName::new("rs-owner"); }
