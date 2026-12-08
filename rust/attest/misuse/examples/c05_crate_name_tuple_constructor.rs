// EXPECT: COMPILER E0423
// ERR: private fields
// MISUSE: CrateName("x") as a tuple constructor.
use misuse::*;
fn main() { let _ = CrateName("rs-owner"); }
