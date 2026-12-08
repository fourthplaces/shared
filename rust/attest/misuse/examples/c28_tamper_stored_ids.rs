// EXPECT: RUNTIME
// MISUSE: edit the ids in a stored row to ids that are not today's.
use misuse::*;
fn main() {
    let (l, w) = (len("1"), Word::new("abc"));
    let good = serde_json::to_value(&l.ask(&w).unwrap()).unwrap();
    let other_q = serde_json::to_value(&l.ask(&Word::new("abd")).unwrap()).unwrap();
    let other_a = serde_json::to_value(&len("2").ask(&w).unwrap()).unwrap();
    let mut a = good.clone(); a["question"] = other_q["question"].clone();
    let mut b = good.clone(); b["attestor"] = other_a["attestor"].clone();
    let ra = serde_json::from_value::<Stored<u64>>(a).unwrap().into_current(&l, &w);
    let rb = serde_json::from_value::<Stored<u64>>(b).unwrap().into_current(&l, &w);
    if matches!(ra, Err(Rejection::DifferentQuestion(_))) && matches!(rb, Err(Rejection::AttestorChanged(_))) { runtime("question edit -> DifferentQuestion, attestor edit -> AttestorChanged"); } else { silent("spoof", "an edit was accepted"); }
}
