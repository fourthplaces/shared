// EXPECT: COMPILER E0308
// ERR: mismatched types
// MISUSE: ask with the wrong question type.
use misuse::*;
use rs_owner as owner;
fn main() { let _ = len("1").ask(&owner::Sentence("x".into())); }
