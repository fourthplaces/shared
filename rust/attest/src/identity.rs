use crate::encoding::{decode_hex, write_hex, Encoder};
use core::fmt;
use serde::{Serialize, Serializer};
use std::collections::BTreeMap;
use unicode_normalization::is_nfc;
use unicode_security::{GeneralSecurityProfile, RestrictionLevel, RestrictionLevelDetection};

/// Preimage domain for attestor ids. Frozen, like the question one.
const ATTESTOR_DOMAIN: &str = "attest/attestor/1";

/// The name a model's prompt digest is hashed and stored under: the one it had when it was a setting the owner passed.
const PROMPT_DIGEST: &str = "prompt_digest";

/// The crate that wrote an attestor.
///
/// Every [`Identity`] carries one and it is hashed into the [`AttestorId`], so two crates that
/// describe "the same" model, prompt and schema still get different ids. [`crate_name!`](crate::crate_name)
/// stamps the name of the crate it is written in (the start of `module_path!()`); nothing else can make a `CrateName`.
///
/// What this does and does not stop. It stops accident: nobody can write a string into a
/// `CrateName`, so a copy-pasted constructor call from another crate gets the pasting crate's name.
/// It does not stop intent: the macro reaches a public, doc-hidden module (`__private`), and
/// a `build.rs` that writes source (a generated call into `__private`) can impersonate another crate. Rust cannot
/// close that without `unsafe` or a trusted build. `ci/check-hatch.sh` fails the build when
/// either appears in source, and a reviewer should treat them like `unsafe`. (A `build.rs` that sets
/// `CARGO_PKG_NAME` changes nothing: the macro does not read it.)
///
/// The name is the crate name as rustc spells it (a package `ai-client` is `ai_client`; an example or a
/// binary is its target's name), so renaming the crate gives every attestor it owns a new
/// id and every stored row goes stale. Pick the owning crate's name once.
///
/// ```compile_fail
/// // There is no constructor from a string.
/// let _ = attest::CrateName::new("some-other-crate");
/// ```
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct CrateName(&'static str);

impl CrateName {
    pub(crate) const fn named(name: &'static str) -> CrateName {
        CrateName(name)
    }
}

impl Serialize for CrateName {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.0)
    }
}

/// Everything that, if it changed, could change an attestor's answers: what its constructor was
/// given. A kind label, the crate that wrote it, a name, and named text parts.
///
/// You do not write one. There is one rule for every kind of attestor: the id is the hash of the
/// kind label, the crate name, the name and every part the constructor wrote, in the order it wrote
/// them. This crate holds no list of kinds: `model`, `function`, `service` and `human` are
/// constructors that write different parts under different labels, and a part cannot be left out
/// because a constructor takes it as an argument. Read one with
/// [`Reader::identity`](crate::Reader::identity) and store it once per [`AttestorId`], so the
/// hash can be explained later. It serializes flat: `{"kind":"function","crate_name":"x","name":"f","version":"1"}`.
///
/// Free text that a person wrote (a prompt, a schema, guidelines) is stored with `\r\n`
/// turned into `\n`, so the same file read under two git line-ending settings is one attestor.
/// Nothing else is changed: settings, names and versions are exactly what you wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Identity {
    kind: &'static str,
    crate_name: CrateName,
    /// What the name is called in the registry row: `name`, or `labeller` for a person, because
    /// a reader of the row asks "which labeller was that?".
    name_key: &'static str,
    name: String,
    parts: Vec<(String, String)>,
}

impl Serialize for Identity {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut m = s.serialize_map(Some(3 + self.parts.len()))?;
        m.serialize_entry("kind", self.kind)?;
        m.serialize_entry("crate_name", &self.crate_name)?;
        m.serialize_entry(self.name_key, &self.name)?;
        for (k, v) in &self.parts {
            m.serialize_entry(k, v)?;
        }
        m.end()
    }
}

/// An identifier (a name, a version, a labeller, a setting's key) is the same text however it was typed, and
/// reads as the one thing it looks like. Three checks, each one standard and none of them a list of ours:
///
/// * NFC (`unicode-normalization`): "e" plus a combining accent and the single letter "e with accent" are one
///   name spelled two ways, so only the composed spelling is accepted.
/// * every character is in the Unicode identifier profile (`unicode-security`, UTS #39 on top of UAX #31's
///   identifier characters): no zero-width or bidirectional control, no space, no symbol, no control character.
///   (That profile has `. _ - :` and the digits; it does not have `+` or `/`.)
/// * one script (UTS #39 "single script" restriction level): a Cyrillic "a" inside a Latin word is a second
///   name that prints as the first.
///
/// What it does not do: a name written wholly in another script that happens to look like a Latin one (all
/// Cyrillic "paypal") is a different, valid name. Catching that takes a confusables table; this crate keeps none.
pub(crate) fn ident(part: &'static str, v: &str) -> Result<String, IdentityError> {
    nonblank(part, v)?;
    check_identifier(v).map_err(|p| IdentityError::new(part, p))?;
    Ok(v.to_owned())
}

fn check_identifier(v: &str) -> Result<(), Problem> {
    if !is_nfc(v) {
        return Err(Problem::NotNfc);
    }
    match v.detect_restriction_level() {
        RestrictionLevel::Unrestricted => {
            // Not an identifier character: say which, because it may be invisible.
            Err(Problem::Char(v.chars().find(|c| !c.identifier_allowed()).unwrap_or('\u{fffd}')))
        }
        level if level <= RestrictionLevel::SingleScript => Ok(()),
        _ => Err(Problem::MixedScript),
    }
}

/// A provider's model identifier (`vendor/model-2026-06-01`): the `/` is the provider's own separator, so each
/// piece between slashes is an identifier and the slash itself is not one of ours to forbid.
pub(crate) fn provider_ident(part: &'static str, v: &str) -> Result<String, IdentityError> {
    nonblank(part, v)?;
    for piece in v.split('/') {
        ident(part, piece)?;
    }
    Ok(v.to_owned())
}

/// Free text (a prompt, a schema, guidelines) only has to be present.
fn text(part: &'static str, v: &str) -> Result<String, IdentityError> {
    nonblank(part, v)?;
    // Until none is left: "a\r\r\nb" must not come out as "a\r\nb", which is a text that
    // normalises again. The registry row keeps this text, and an id rebuilt from the row must be
    // the id it came from.
    let mut out = v.to_owned();
    while out.contains("\r\n") {
        out = out.replace("\r\n", "\n");
    }
    Ok(out)
}

fn nonblank(part: &'static str, v: &str) -> Result<(), IdentityError> {
    if v.trim().is_empty() {
        return Err(IdentityError::new(part, Problem::Blank));
    }
    Ok(())
}

impl Identity {
    pub(crate) fn function(crate_name: CrateName, name: &str, version: &str) -> Result<Identity, IdentityError> {
        Self::named_version("function", crate_name, name, version)
    }

    pub(crate) fn service(crate_name: CrateName, name: &str, version: &str) -> Result<Identity, IdentityError> {
        Self::named_version("service", crate_name, name, version)
    }

    fn named_version(kind: &'static str, crate_name: CrateName, name: &str, version: &str) -> Result<Identity, IdentityError> {
        Ok(Identity { kind, crate_name, name_key: "name", name: ident("name", name)?, parts: vec![("version".into(), ident("version", version)?)] })
    }

    pub(crate) fn human(crate_name: CrateName, labeller: &str, guidelines: &str) -> Result<Identity, IdentityError> {
        Ok(Identity {
            kind: "human",
            crate_name,
            name_key: "labeller",
            name: ident("labeller", labeller)?,
            parts: vec![("guidelines".into(), text("guidelines", guidelines)?)],
        })
    }

    pub(crate) fn model(crate_name: CrateName, m: &crate::ModelConfig<'_>) -> Result<Identity, IdentityError> {
        let name = ident("name", m.name)?;
        let mut parts = vec![
            ("model".to_owned(), provider_ident("model", m.model)?),
            ("prompt".to_owned(), text("prompt", m.prompt)?),
            ("schema".to_owned(), text("schema", m.schema)?),
        ];
        // A repeated key is refused, not overwritten: two settings of one name cannot both be
        // the one the call used. Sorted, so the order the caller listed them in is not identity.
        let mut parameters = BTreeMap::new();
        // Written under the key `prompt_digest` among the settings, as it was when it was a parameter the owner had to
        // remember to pass, so an id made that way is the id made now. A setting of that name is refused as a duplicate.
        nonblank(PROMPT_DIGEST, m.prompt_digest)?;
        parameters.insert(PROMPT_DIGEST, m.prompt_digest);
        for (k, v) in m.parameters {
            ident("parameter key", k)?;
            // A setting with no value is almost always a forgotten one, like an empty prompt; to say "not set", leave it out.
            nonblank("parameter value", v)?;
            if parameters.insert(*k, *v).is_some() {
                return Err(IdentityError::new(k, Problem::Duplicate));
            }
        }
        parts.extend(parameters.into_iter().map(|(k, v)| (format!("param:{k}"), v.to_owned())));
        Ok(Identity { kind: "model", crate_name, name_key: "name", name, parts })
    }

    /// The value an owner passed under `key` in [`ModelConfig::parameters`](crate::ModelConfig::parameters), exactly as passed.
    /// `None` when that key was not passed, and always `None` for a `function`, `service` or `human` attestor, which have no
    /// parameters. A model's prompt digest is stored among them under `prompt_digest` (so its id is the id it always had), but
    /// it is read with [`prompt_digest`](Identity::prompt_digest), which says what it is. It shows text that was already built
    /// and makes nothing: it cannot forge an attestor, and an [`AttestorId`] still cannot be made from text.
    pub fn parameter(&self, key: &str) -> Option<&str> {
        self.setting(key)
    }

    /// The prompt digest the owner built a model attestor with ([`ModelConfig::prompt_digest`](crate::ModelConfig::prompt_digest)).
    /// `Some` for a model, always; `None` for a function, a service and a human, which have no prompt to digest.
    /// A store that keeps which prompt an answer came from reads it here, so a `NULL` in its column means "no prompt" and
    /// never "forgotten".
    pub fn prompt_digest(&self) -> Option<&str> {
        self.setting(PROMPT_DIGEST)
    }

    fn setting(&self, key: &str) -> Option<&str> {
        self.parts.iter().find(|(k, _)| k.strip_prefix("param:") == Some(key)).map(|(_, v)| v.as_str())
    }

    /// What stays the same when this attestor's version moves: its kind, the crate that wrote
    /// it and its name (a person's `labeller`).
    pub fn role(&self) -> Role {
        Role { kind: self.kind.to_owned(), crate_name: self.crate_name.0.to_owned(), name: self.name.clone() }
    }

    pub(crate) fn id(&self) -> AttestorId {
        let mut e = Encoder::new();
        e.str(ATTESTOR_DOMAIN);
        e.str(self.kind);
        e.str(self.crate_name.0);
        e.str(&self.name);
        e.u64(self.parts.len() as u64);
        for (k, v) in &self.parts {
            e.str(k);
            e.str(v);
        }
        AttestorId { digest: e.finish() }
    }
}

/// Which job an attestor does, apart from which version of it is running: its kind, the crate
/// that wrote it, and its name (a person's `labeller`).
///
/// An answer that rests on another answer remembers the *role* that gave it, not the version.
/// So a new version of the summariser that says the same words changes nothing downstream,
/// and a translator that says the same words as the summariser is still not the summariser.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Role {
    kind: String,
    crate_name: String,
    name: String,
}

impl Role {
    pub(crate) fn from_wire(kind: &str, crate_name: &str, name: &str) -> Result<Role, &'static str> {
        if kind.trim().is_empty() || crate_name.trim().is_empty() || name.trim().is_empty() {
            return Err("role with a blank kind, crate name or name");
        }
        Ok(Role { kind: kind.to_owned(), crate_name: crate_name.to_owned(), name: name.to_owned() })
    }

    /// Its name (a person's `labeller`).
    pub fn name(&self) -> &str {
        &self.name
    }

    pub(crate) fn kind_text(&self) -> &str {
        &self.kind
    }

    pub(crate) fn crate_name_text(&self) -> &str {
        &self.crate_name
    }
}

/// `{"kind":"model","crate_name":"my_crate","name":"triage"}`: the same shape a stored basis keeps
/// for the role that gave an upstream answer, and the key of a `(question, role)` index.
/// Serialize only: nobody can make a role from text.
impl Serialize for Role {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut st = s.serialize_struct("Role", 3)?;
        st.serialize_field("kind", &self.kind)?;
        st.serialize_field("crate_name", &self.crate_name)?;
        st.serialize_field("name", &self.name)?;
        st.end()
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} {} ({})", self.kind, self.name, self.crate_name)
    }
}

/// An identity part (of an attestor, or of the state an answer rests on) that cannot stand: it is
/// empty, it holds a character an identifier cannot (an invisible or bidirectional control, a space, a
/// symbol), it is not in NFC, it mixes scripts (so it would name a second role for the job of the one it
/// looks like), or a model setting is given twice. Nobody branches on which, so the cause is in the message
/// and not in a variant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityError {
    part: String,
    problem: Problem,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Problem {
    Blank,
    Char(char),
    NotNfc,
    MixedScript,
    Duplicate,
}

impl IdentityError {
    pub(crate) fn new(part: &str, problem: Problem) -> IdentityError {
        IdentityError { part: part.to_owned(), problem }
    }
}

impl fmt::Display for IdentityError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let part = &self.part;
        match self.problem {
            Problem::Blank => write!(f, "identity part `{part}` is empty"),
            Problem::Char(c) => write!(
                f,
                "identity part `{part}` contains {c:?} (U+{:04X}), which an identifier cannot hold (an invisible or bidirectional control, a space, a symbol; letters, digits and . _ - : are fine)",
                c as u32
            ),
            Problem::NotNfc => write!(f, "identity part `{part}` is not in Unicode normalization form NFC: the same text can be spelled two ways, so write the composed one"),
            Problem::MixedScript => write!(f, "identity part `{part}` mixes scripts (a letter from another alphabet that looks like a Latin one would make a second name that prints as the first)"),
            Problem::Duplicate => write!(f, "identity setting `{part}` is given twice"),
        }
    }
}

impl std::error::Error for IdentityError {}

/// The identity of an attestor: SHA-256 over its [`Identity`], domain-separated.
///
/// Printed as `at1:<64 hex>`. It says nothing about what kind of attestor it is, and nothing can
/// read that off it: a kind claimed by a stored row is a claim until the row has been checked,
/// so no method returns one. What an id was made from is the registry row, [`Identity`]. You
/// cannot parse one from text or write one as a literal: the sources are
/// [`Reader::id`](crate::Reader::id) and records read back through [`Stored`](crate::Stored).
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AttestorId {
    digest: [u8; 32],
}

impl AttestorId {
    pub(crate) fn parse(s: &str) -> Result<AttestorId, &'static str> {
        let hex = s.strip_prefix("at1:").ok_or("attestor id: unsupported derivation prefix")?;
        Ok(AttestorId { digest: decode_hex(hex)? })
    }
}

impl Serialize for AttestorId {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl fmt::Display for AttestorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("at1:")?;
        write_hex(f, &self.digest)
    }
}

impl fmt::Debug for AttestorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AttestorId({self})")
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, reason = "unit tests assert by panicking")]
    use super::*;

    fn func(crate_name: &'static str, version: &str) -> Identity {
        Identity::function(CrateName::named(crate_name), "f", version).unwrap()
    }

    fn model(prompt: &'static str, parameters: &'static [(&'static str, &'static str)]) -> Identity {
        Identity::model(CrateName::named("x"), &crate::ModelConfig { name: "m", model: "m-1", prompt, schema: "s", prompt_digest: "d", parameters }).unwrap()
    }

    #[test]
    fn version_bump_changes_id() {
        assert_ne!(func("x", "1").id(), func("x", "2").id());
    }

    #[test]
    fn crate_name_changes_id() {
        assert_ne!(func("crate-a", "1").id(), func("crate-b", "1").id());
    }

    #[test]
    fn kind_changes_id_with_same_strings() {
        let o = CrateName::named("x");
        let f = Identity::function(o, "x", "1").unwrap().id();
        let s = Identity::service(o, "x", "1").unwrap().id();
        assert_ne!(f, s);
    }

    #[test]
    fn parameter_order_is_irrelevant_and_values_matter() {
        let a = model("p", &[("t", "0"), ("seed", "1")]).id();
        let b = model("p", &[("seed", "1"), ("t", "0")]).id();
        let c = model("p", &[("seed", "1"), ("t", "0.2")]).id();
        assert_eq!(a, b);
        assert_ne!(a, c);
    }

    #[test]
    fn crlf_in_free_text_is_one_attestor_but_nothing_else_is_touched() {
        let lf_id = model("line one\nline two\n", &[]).id();
        assert_eq!(lf_id, model("line one\r\nline two\r\n", &[]).id());
        assert_ne!(lf_id, model("line one\rline two\n", &[]).id(), "a lone CR is not a line ending this crate rewrites");
        let human = |g: &str| Identity::human(CrateName::named("x"), "p", g).unwrap().id();
        assert_eq!(human("a\nb"), human("a\r\nb"));
    }

    #[test]
    fn crlf_normalisation_is_a_fixpoint() {
        // "a\r\r\nb" used to come out as "a\r\nb", which a registry row would hand back to be
        // normalised AGAIN into a second attestor id.
        let once = text("guidelines", "a\r\r\nb").unwrap();
        assert_eq!(once, "a\nb");
        assert_eq!(text("guidelines", &once).unwrap(), once);
        assert_eq!(text("guidelines", "a\r\r\r\n\r\nb").unwrap(), "a\n\nb");
    }

    #[test]
    fn empty_required_field_is_refused() {
        let e = Identity::function(CrateName::named("x"), "f", "").unwrap_err();
        assert_eq!(e.to_string(), "identity part `version` is empty");
    }

    // The same bytes are written by evidence/golden_layout.py with hashlib only, which does not import the crate.
    #[test]
    fn golden_ids_are_frozen() {
        let o = CrateName::named("golden");
        assert_eq!(
            Identity::function(o, "f", "1").unwrap().id().to_string(),
            "at1:07ac7b6c1e3b93c06da549a482d6e8d405191dee88db9b6a96a8dc9cfa13a7d8"
        );
        let m = Identity::model(
            o,
            &crate::ModelConfig { name: "triage", model: "m-1", prompt: "the prompt", schema: r#"{"enum":[]}"#, prompt_digest: "d1", parameters: &[("temperature", "0"), ("seed", "1")] },
        )
        .unwrap();
        assert_eq!(m.id().to_string(), "at1:66feff5f87e5cbd91301fe05b1dd5d15b3e851817323467f81fd809bf1e82e56");
        assert_eq!(
            Identity::human(o, "person:7", "guide-1").unwrap().id().to_string(),
            "at1:bff9cfe304509b7f93ee55d8290c77c8e395401a97ca3bb9ede9519b181e0f98"
        );
    }

    #[test]
    fn role_is_what_a_version_bump_leaves_alone() {
        assert_eq!(func("x", "1").role(), func("x", "2").role());
        assert_ne!(func("x", "1").role(), func("y", "1").role(), "another crate's function of the same name is another role");
        let o = CrateName::named("x");
        assert_ne!(Identity::function(o, "n", "1").unwrap().role(), Identity::service(o, "n", "1").unwrap().role());
        assert_eq!(Identity::human(o, "person:7", "g1").unwrap().role(), Identity::human(o, "person:7", "g2").unwrap().role());
        assert_eq!(model("p1", &[]).role(), model("p2", &[]).role());
    }

    #[test]
    fn identity_serializes_flat_for_a_registry() {
        assert_eq!(serde_json::to_string(&func("x", "1")).unwrap(), r#"{"kind":"function","crate_name":"x","name":"f","version":"1"}"#);
        let j = serde_json::to_value(model("the prompt", &[("seed", "1")])).unwrap();
        assert_eq!((j["prompt"].as_str(), j["param:seed"].as_str()), (Some("the prompt"), Some("1")));
    }

    #[test]
    fn an_identifier_is_its_own_trim_and_has_no_control_character() {
        let id = |name: &str| Identity::function(CrateName::named("x"), name, "1");
        assert!(id("triage").is_ok());
        assert_eq!(id("triage ").unwrap_err(), IdentityError::new("name", Problem::Char(' ')));
        assert_eq!(id(" triage").unwrap_err(), IdentityError::new("name", Problem::Char(' ')));
        assert_eq!(id("a\nb").unwrap_err(), IdentityError::new("name", Problem::Char('\n')));
        assert_eq!(id("  ").unwrap_err(), IdentityError::new("name", Problem::Blank));
        // Free text is free: a prompt may end in a newline.
        assert!(Identity::model(CrateName::named("x"), &crate::ModelConfig { name: "m", model: "m-1", prompt: "prompt\n", schema: "s", prompt_digest: "d", parameters: &[] }).is_ok());
    }

    #[test]
    fn a_name_is_nfc_in_one_script_and_made_of_identifier_characters() {
        let id = |name: &str| Identity::function(CrateName::named("x"), name, "1");
        // what is fine: ASCII with . _ - :, digits, one non-Latin script, accents in the composed form
        for ok in ["triage", "person:pseudonym-7", "a.b_c-d", "caf\u{e9}", "\u{6771}\u{4eac}", "\u{43f}\u{440}\u{438}\u{43c}\u{435}\u{440}", "2026-10"] {
            assert!(id(ok).is_ok(), "{ok:?}");
        }
        assert_eq!(id("tri\u{200b}age").unwrap_err(), IdentityError::new("name", Problem::Char('\u{200b}')), "zero-width space");
        assert_eq!(id("tri\u{202e}age").unwrap_err(), IdentityError::new("name", Problem::Char('\u{202e}')), "bidi override");
        assert_eq!(id("cafe\u{301}").unwrap_err(), IdentityError::new("name", Problem::NotNfc), "NFD");
        assert_eq!(id("\u{430}pple").unwrap_err(), IdentityError::new("name", Problem::MixedScript), "Cyrillic a in a Latin name");
        assert_eq!(id("a+b").unwrap_err(), IdentityError::new("name", Problem::Char('+')));
        // a provider's identifier keeps its slash, and each piece is still an identifier
        let m = |model: &'static str| Identity::model(CrateName::named("x"), &crate::ModelConfig { name: "m", model, prompt: "p", schema: "s", prompt_digest: "d", parameters: &[] });
        assert!(m("vendor/model-2026-06-01").is_ok());
        assert!(m("vendor/m\u{430}del").is_err());
        assert!(m("vendor//x").is_err());
    }

    #[test]
    fn a_person_is_a_labeller_in_the_registry_row() {
        let j = serde_json::to_string(&Identity::human(CrateName::named("x"), "person:7", "g").unwrap()).unwrap();
        assert_eq!(j, r#"{"kind":"human","crate_name":"x","labeller":"person:7","guidelines":"g"}"#);
    }

    #[test]
    fn a_role_serializes_as_the_stored_basis_keeps_it() {
        assert_eq!(serde_json::to_string(&func("x", "1").role()).unwrap(), r#"{"kind":"function","crate_name":"x","name":"f"}"#);
    }

    #[test]
    fn a_setting_given_twice_is_refused() {
        let m = crate::ModelConfig { name: "m", model: "m-1", prompt: "p", schema: "s", prompt_digest: "d", parameters: &[("t", "0"), ("t", "1")] };
        assert_eq!(Identity::model(CrateName::named("x"), &m).unwrap_err().to_string(), "identity setting `t` is given twice");
    }

    #[test]
    fn display_round_trips() {
        let id = func("x", "1").id();
        assert_eq!(AttestorId::parse(&id.to_string()).unwrap(), id);
    }

    /// Finding 26 of the 2026-10-09 audit: the README called this the Cargo package name. It is whatever rustc puts first in `module_path!()`,
    /// which is the crate as compiled (a package `ai-client` is `ai_client`) and, for an example or a binary, its target's name.
    #[test]
    fn the_crate_name_is_the_compiled_crate_and_not_the_package() {
        let text = |module_path: &'static str| serde_json::to_string(&crate::__private::crate_name(module_path)).unwrap();
        assert_eq!(text("ai_client::json::tests"), r#""ai_client""#);
        assert_eq!(text("a_binary_or_example"), r#""a_binary_or_example""#);
    }

    /// A sentence cannot be run, so the README and the two doc examples are read: the day one goes back to the package name, this is red.
    #[test]
    fn the_words_say_the_compiled_crate_name() {
        let readme = include_str!("../README.md");
        assert!(readme.contains("not the Cargo package name"), "the README must say a CrateName is not the Cargo package name");
        assert!(!readme.contains("is the Cargo *package* name"), "the README calls a CrateName the Cargo package name");
        let hyphenated = concat!("my", "-crate");
        for (file, text) in [("identity.rs", include_str!("identity.rs")), ("basis.rs", include_str!("basis.rs"))] {
            assert!(!text.contains(hyphenated), "{file}: an example spells a crate name with a hyphen, which rustc never does");
        }
    }
}
