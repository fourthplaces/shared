// EXPECT: COMPILER E0277
// ERR: has no canonical encoding
// MISUSE: an unordered collection encoded in hash order (no `set` marker).
use misuse::*;
use std::collections::HashSet;
#[derive(Question)] #[question(kind = "m.hs.v1", output = ())] struct P { tags: HashSet<String> }
fn main() {}
