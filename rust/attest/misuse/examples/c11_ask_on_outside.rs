// EXPECT: COMPILER E0599
// ERR: no method named `ask`
// MISUSE: ask an attestor whose answers come from outside (a person).
use misuse::*;
use rs_owner as owner;
fn main() { let l = owner::labeller(); let _ = l.ask(&owner::Verdict("x".into())); }
