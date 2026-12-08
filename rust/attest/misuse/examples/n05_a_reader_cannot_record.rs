// EXPECT: COMPILER E0599
// ERR: no method named `record`
// MISUSE: code that only checks rows holds a Reader, which has no `record` and no `ask`.
use misuse::*;
use rs_owner as owner;
fn check_only(r: &Reader<owner::Sentence, bool>) { let _ = r.record(&owner::Sentence("x".into()), Answer::Given(true)); }
fn main() {}
