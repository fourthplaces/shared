// EXPECT: COMPILER E0599
// ERR: no method named `record`
// MISUSE: hand an answer to a function.
use misuse::*;
use rs_owner as owner;
fn main() { let c = owner::counter(); let _ = c.record(&owner::Sentence("x".into()), Answer::Given(1)); }
