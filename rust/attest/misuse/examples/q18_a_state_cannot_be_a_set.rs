// EXPECT: COMPILER msg
// ERR: `set` is gone
// MISUSE: `#[question(state, set)]`: a state is one value read at one version, so there is no set of them (and `set` is gone from every field: a set is a `BTreeSet`).
use attest::*;
#[derive(Question)] #[question(kind = "q.q.v1", output = ())]
struct Q { about: String, #[question(state, set)] rules: Versioned<()> }
fn main() {}
