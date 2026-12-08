// EXPECT: COMPILER E0277
// ERR: marked #[question(upstream, about = ...)]
// MISUSE: a field that holds another answer, left unmarked (five of the gauntlet's reports hit this). It is a plain field, so it must be encodable, and the error now names `#[question(upstream, about = ...)]` for an `Attestation` and `#[question(state)]` for a `Versioned`.
use misuse::*;
#[derive(Question)] #[question(kind = "g.d.v1", output = u64)] struct D(String);
#[derive(Question)] #[question(kind = "g.q.v1", output = ())] struct Q { about: String, said: Attestation<D, u64> }
fn main() {}
