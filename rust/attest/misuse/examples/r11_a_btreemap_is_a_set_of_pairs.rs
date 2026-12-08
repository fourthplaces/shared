// EXPECT: RUNTIME
// MISUSE: a map field. A `BTreeMap` is a set of (key, value) pairs: built in any order it is one id, and a function that reads it reads the very map the id was made from. (Revision 2: a `HashMap` marked `set`; a `HashMap` is not encodable now: see c43b.)
use misuse::*;
use std::collections::BTreeMap;
#[derive(Question)] #[question(kind = "m.tally.v1", output = ())] struct Tally { by_name: BTreeMap<String, u64> }
fn main() {
    let t = |pairs: &[(&str, u64)]| Tally { by_name: pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect() };
    let forward = QuestionId::from_question(&t(&[("a", 1), ("b", 2), ("c", 3), ("d", 4), ("e", 5)]));
    let backward = QuestionId::from_question(&t(&[("e", 5), ("d", 4), ("c", 3), ("b", 2), ("a", 1)]));
    let other = QuestionId::from_question(&t(&[("a", 1), ("b", 2), ("c", 3), ("d", 4), ("e", 6)]));
    if forward == backward && forward != other { runtime("one id for either build order; a changed value is another id"); } else { silent("churn", "map order moved the id"); }
}
