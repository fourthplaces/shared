#![allow(dead_code)]
pub use attest::*;
pub use serde::de::DeserializeOwned;
pub use serde::{Deserialize, Serialize};
pub use serde_json::json;

#[derive(Question)]
#[question(kind = "m.word.v1", output = u64)]
pub struct Word(pub String);
impl Word {
    pub fn new(s: &str) -> Word {
        Word(s.into())
    }
}

/// A case that answers its words in a type other than `u64` writes `word_of!(TheType);` and gets its own `Word`, which
/// shadows the one above: a question names its answer type, so one `Word` cannot be answered as `f64` here and `String` there.
#[macro_export]
macro_rules! word_of {
    ($out:ty) => {
        #[derive($crate::Question)]
        #[question(kind = "m.word.v1", output = $out)]
        pub(crate) struct Word(pub String);
        impl Word {
            pub fn new(s: &str) -> Word {
                Word(s.into())
            }
        }
    };
}

fn len_of(w: &Word) -> Answer<u64> {
    if w.0.is_empty() {
        return Answer::Declined { detail: "empty".into() };
    }
    Answer::Given(w.0.len() as u64)
}

/// A function the library runs, at a version of the caller's choosing.
pub fn len(v: &str) -> Function<Word, u64> {
    Function::new(crate_name!(), "len", v, len_of).unwrap()
}

/// An attestor of u64s whose answers are handed in, for rows we write by hand.
pub fn draw() -> Attestor<Word, u64> {
    Attestor::service(crate_name!(), "draw", "1").unwrap()
}

pub fn store<I: Question, A: Serialize + DeserializeOwned>(a: &Attestation<I, A>) -> Stored<A> {
    serde_json::from_value(serde_json::to_value(a).unwrap()).unwrap()
}

/// sev: wrong-answer = a wrong or foreign answer is served as current;
///      spoof = provenance can be claimed falsely; churn = fail-safe permanent re-asking / staleness;
///      poison = write succeeds, read fails; design = documented limit, nothing enforces it
pub fn silent(sev: &str, msg: &str) {
    println!("VERDICT=SILENT SEV={sev} | {msg}");
}
pub fn runtime(msg: &str) {
    println!("VERDICT=RUNTIME | {msg}");
}
