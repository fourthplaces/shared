// EXPECT: COMPILER E0004
// ERR: non-exhaustive
// MISUSE: match AttestorKind exhaustively without a wildcard.
use misuse::*;
fn main() { let k = AttestorKind::Human; match k { AttestorKind::Model | AttestorKind::Function | AttestorKind::Service | AttestorKind::Human | AttestorKind::Composite => {} } }
