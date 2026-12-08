//! Stands in for a crate that owns attestors (an organ). Package name `rs-owner`, so `crate_name!()` written
//! here stamps "rs-owner".
use attest::*;
use serde::de::DeserializeOwned;
use serde::Serialize;

#[derive(Question)]
#[question(kind = "owner.sentence.v1", output = u64)]
pub struct Sentence(pub String);

// A question names its answer type, so the yes-or-no attestors below ask a question of their own.
#[derive(Question)]
#[question(kind = "owner.verdict.v1", output = bool)]
pub struct Verdict(pub String);

fn count(s: &Sentence) -> Answer<u64> {
    Answer::Given(s.0.split_whitespace().count() as u64)
}

/// A function: the library runs it, nobody outside can hand it an answer.
pub fn counter() -> Function<Sentence, u64> {
    Function::new(crate_name!(), "owner-count", "1", count).unwrap()
}

/// A person: nobody outside can make it run.
pub fn labeller() -> Attestor<Verdict, bool> {
    Attestor::human(crate_name!(), "person:owner", "g1").unwrap()
}

/// A model with a fixed prompt, built by the owner.
pub fn reference_model() -> Attestor<Verdict, bool> {
    Attestor::model(crate_name!(), ModelConfig { name: "reference", model: "m-1", prompt: "P", schema: "{}", prompt_digest: "d", parameters: &[] }).unwrap()
}

/// A generic kit living in a shared crate that stamps `crate_name!()` itself: whoever instantiates it speaks in THIS crate's name.
pub fn model_kit<Q: Question<Output = A>, A: Serialize + DeserializeOwned + PartialEq>(model: &str, prompt: &'static str, schema: &'static str) -> Attestor<Q, A> {
    Attestor::model(crate_name!(), ModelConfig { name: "reference", model, prompt, schema, prompt_digest: "d", parameters: &[] }).unwrap()
}

/// The same kit written the way the README says: the caller passes its own `CrateName`.
pub fn model_kit_with_origin<Q: Question<Output = A>, A: Serialize + DeserializeOwned + PartialEq>(crate_name: CrateName, model: &str, prompt: &'static str, schema: &'static str) -> Attestor<Q, A> {
    Attestor::model(crate_name, ModelConfig { name: "reference", model, prompt, schema, prompt_digest: "d", parameters: &[] }).unwrap()
}

/// A handle that lets any dependent crate speak as this one: `pub const CRATE: CrateName = crate_name!();`, the pattern the README warns about. It is
/// here on purpose (misuse q29); `ci/check-hatch.sh` fails the build on it.
pub const CRATE: CrateName = crate_name!();
