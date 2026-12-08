//! The one escape hatch. Everything the derives generate goes through here, and so does
//! everything that would let a hand-written type pretend to be derived: the seals and the crate_name
//! stamp.
//!
//! Nothing in this module is for people. `ci/check-hatch.sh` fails the build when hand-written
//! source mentions it. Generated code is expanded, never written, so it does not trip the check.

use crate::identity::CrateName;

pub use crate::basis::{Expect, Named, Names};
pub use crate::encoding::{Encoder, Record};

/// Seals a trait: only this crate's impls and the derives' impls exist.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not derived for the role `{Tag}`",
    label = "this trait is derived, never written by hand",
    note = "use #[derive(Question)] or #[derive(Encode)]; the attest README says why"
)]
pub trait Sealed<Tag> {}

/// Which trait a [`Sealed`] impl is for. One seal per trait, so being derivable for one
/// (a plain value) never opens another (a question).
pub mod tag {
    /// `Encode`
    pub enum Encode {}
    /// `Question`
    pub enum Question {}
    /// `Rests`
    pub enum Rests {}
    /// `Expect`
    pub enum Expect {}
}

/// Stamp the crate name of the code being expanded: the part of `module_path!()` before the first `::`.
/// rustc puts the crate's own name there (hyphens as underscores; for an example or a binary, its target's name), so no
/// environment variable is read and a `build.rs` has nothing to override.
pub const fn crate_name(module_path: &'static str) -> CrateName {
    let bytes = module_path.as_bytes();
    let mut rest = bytes;
    while let [first, tail @ ..] = rest {
        if *first == b':' {
            break;
        }
        rest = tail;
    }
    let (name, _) = bytes.split_at(bytes.len() - rest.len());
    match core::str::from_utf8(name) {
        Ok(name) => CrateName::named(name),
        // A prefix of a `&str` cut before an ASCII colon is valid UTF-8; this arm is the compiler's proof obligation.
        Err(_) => panic!("module_path!() did not start with a crate name"),
    }
}
