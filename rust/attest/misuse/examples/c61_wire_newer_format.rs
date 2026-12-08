// EXPECT: RUNTIME
// MISUSE: a row from a newer writer is an error, never AttestorChanged.
use misuse::*;
fn main() {
    match serde_json::from_str::<Stored<u64>>(r#"{"format":"attest/99","whatever":1}"#) { Err(e) => runtime(&format!("Err: {e}")), Ok(_) => silent("wrong-answer", "newer format read") }
}
