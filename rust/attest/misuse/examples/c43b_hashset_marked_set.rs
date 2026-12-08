// EXPECT: COMPILER msg
// ERR: `set` is gone
// MISUSE: a HashSet field marked `set`. The flag is gone: a set is a `BTreeSet` (a `HashSet` iterates in a different order in every process, so a function that reads it could answer one id two ways).
use misuse::*;
use std::collections::HashSet;
#[derive(Question)] #[question(kind = "m.hs.v1", output = ())] struct P { #[question(set)] tags: HashSet<String> }
fn main() {}
