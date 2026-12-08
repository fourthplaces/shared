// EXPECT: COMPILER E0004
// ERR: non-exhaustive
// MISUSE: match Reason exhaustively without a wildcard.
use misuse::*;
fn main() { let r = Reason::Refused; match r { Reason::Refused => {}, Reason::Malformed => {} } }
