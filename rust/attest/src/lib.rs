#![forbid(unsafe_code)]
#![deny(missing_docs)]
#![doc = include_str!("../README.md")]

// The derives name `::attest::...`; this makes that path resolve inside this crate too.
extern crate self as attest;

mod answer;
mod attestation;
mod attestor;
mod basis;
mod canon;
mod encoding;
mod identity;

#[doc(hidden)]
pub mod __private;

pub use answer::Answer;
pub use attest_derive::{Encode, Question};
pub use attestation::{Attestation, Rejection, Stored, WrongQuestion};
pub use attestor::{Attestor, Function, ModelConfig, RecordFailed, Reader};
pub use basis::{AnswerDigest, AnswerSet, Basis, Link, Rests, StateRef, Versioned};
pub use encoding::{Encode, Question, QuestionId};
pub use identity::{AttestorId, CrateName, Identity, IdentityError, Role};

/// The [`CrateName`] of the crate this is written in: its crate name as rustc spells it (a package `ai-client` is `ai_client`; an example or binary is its target's name), read at compile time
/// from `module_path!()` in the caller's crate, so no environment variable is involved. Write it once per crate, `const CRATE: CrateName = crate_name!();`, and pass
/// it to every constructor. A kit crate shared by several other crates should take a `CrateName` as
/// a parameter instead, or every one of them will speak as the kit.
///
/// ```
/// use attest::{crate_name, CrateName};
/// const CRATE: CrateName = crate_name!();
/// # let _ = CRATE;
/// ```
#[macro_export]
macro_rules! crate_name {
    () => {
        $crate::__private::crate_name(::core::module_path!())
    };
}
