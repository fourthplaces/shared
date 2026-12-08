// EXPECT: SILENT spoof
// MISUSE: branch on Stored::attestor().kind() before the check. ACCEPTED: documented as a claim until into_current has passed.
use misuse::*;
fn main() {
    let a = draw().record(&Word::new("x"), Answer::Given(1)).unwrap();
    let mut j = serde_json::to_value(&a).unwrap();
    let human = serde_json::to_value(&rs_owner::labeller().record(&rs_owner::Sentence("x".into()), Answer::Given(true)).unwrap()).unwrap();
    j["attestor"] = human["attestor"].clone();
    let s: Stored<u64> = serde_json::from_value(j).unwrap();
    silent("spoof", &format!("Stored::attestor().kind() reads {:?} for a service's digest; any policy that branches on it before the check is fooled", s.attestor().kind()));
}
