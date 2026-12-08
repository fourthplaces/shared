// EXPECT: RUNTIME
// MISUSE: the answer type gains a #[serde(default)] field without a version bump.
use misuse::*;
mod old { use misuse::*; #[derive(Serialize, Deserialize)] pub struct A { pub a: u64 } }
mod new { use misuse::*; #[derive(Serialize, Deserialize)] pub struct A { pub a: u64, #[serde(default)] pub b: u64 } }
fn main() {
    let text = serde_json::to_string(&json!({"given": {"a": 1}})).unwrap();
    let digest_old = { let a: Answer<old::A> = serde_json::from_str(&text).unwrap(); serde_json::to_string(&a).unwrap() };
    let digest_new = { let a: Answer<new::A> = serde_json::from_str(&text).unwrap(); serde_json::to_string(&a).unwrap() };
    if digest_old != digest_new { runtime(&format!("old-shape row re-serializes differently ({digest_old} vs {digest_new}); the digest check refuses it at read")); } else { silent("wrong-answer", "same shape"); }
}
