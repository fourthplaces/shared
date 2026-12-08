// EXPECT: RUNTIME
// MISUSE: an answer type that holds a HashSet: serde cannot tell it from a Vec and its order differs from one build to the next, so the digest of the row
//   read back would not match the digest written beside it (revision 2: every such row was written, then refused at read, 50 of 50). Now the
//   round trip at the door sees the different digest and refuses the write: nothing is paid for and then unreadable. (A set of one or two
//   elements can read back in the same order by chance and pass; the README still says use Vec or BTreeSet.)
use misuse::*;
word_of!(HashSet<String>);
use std::collections::HashSet;
fn main() {
    let a: Attestor<Word, HashSet<String>> = Attestor::service(crate_name!(), "tags", "1").unwrap();
    let (mut refused, mut unreadable) = (0, 0);
    for i in 0..50 {
        let set: HashSet<String> = (0..8).map(|j| format!("tag-{i}-{j}")).collect();
        match a.record(&Word::new("x"), Answer::Given(set)) {
            Err(_) => refused += 1,
            Ok(made) => if serde_json::from_str::<Stored<HashSet<String>>>(&serde_json::to_string(&made).unwrap()).is_err() { unreadable += 1 },
        }
    }
    if unreadable == 0 && refused > 0 { runtime(&format!("{refused} of 50 HashSet answers refused at write; none written and then unreadable")); } else { silent("poison", &format!("{unreadable} written then refused at read")); }
}
