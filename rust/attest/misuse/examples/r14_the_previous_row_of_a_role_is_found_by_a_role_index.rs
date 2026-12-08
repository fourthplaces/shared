// EXPECT: RUNTIME
// MISUSE: following the README's advice (key rows by question AND attestor) a bumped attestor MISSES, so `AttestorChanged` never fires and the old answer cannot be shown while the refresh
//   runs. The second index, (question, role), finds the previous row: `Role` serializes, and `into_current` on that row says `AttestorChanged` with the old answer readable.
use misuse::*;
use std::collections::HashMap;
fn main() {
    let (v1, v2) = (len("1"), len("2"));
    let w = Word::new("abc");
    let mut by_attestor: HashMap<(String, String), String> = HashMap::new();
    let mut by_role: HashMap<(String, String), String> = HashMap::new();
    let row = serde_json::to_string(&v1.ask(&w).unwrap()).unwrap();
    by_attestor.insert((QuestionId::from_question(&w).unwrap().to_string(), v1.id().to_string()), row.clone());
    by_role.insert((QuestionId::from_question(&w).unwrap().to_string(), serde_json::to_string(&v1.identity().role()).unwrap()), row);
    let miss = by_attestor.get(&(QuestionId::from_question(&w).unwrap().to_string(), v2.id().to_string())).is_none();
    let found = by_role.get(&(QuestionId::from_question(&w).unwrap().to_string(), serde_json::to_string(&v2.identity().role()).unwrap())).cloned();
    let shown = found.map(|j| serde_json::from_str::<Stored<u64>>(&j).unwrap()).map(|s| match s.into_current(&v2, &w) { Err(Rejection::AttestorChanged(old)) => matches!(old.unverified(), Answer::Given(3)), _ => false });
    if miss && shown == Some(true) { runtime("the (question, attestor) key misses after a bump; the (question, role) key finds the old answer, AttestorChanged"); } else { silent("design", "the old row cannot be found"); }
}
