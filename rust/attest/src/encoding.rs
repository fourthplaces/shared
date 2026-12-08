use crate::__private::{tag, Sealed};
use std::collections::{BTreeMap, BTreeSet};
use crate::attestation::WrongQuestion;
use crate::basis::{Basis, Expect, Rests};
use crate::identity::AttestorId;
use core::fmt;
use serde::de::DeserializeOwned;
use serde::Serialize;
use sha2::{Digest, Sha256};

/// Preimage domain for question ids. Frozen: changing it changes every id ever issued, so it still says `input`,
/// the word this crate used for a question before the rename. A hashed word is a wire format and never renames.
pub(crate) const QUESTION_DOMAIN: &str = "attest/input/1";

const T_INT: u8 = 1;
const T_BOOL: u8 = 3;
const T_STR: u8 = 4;
const T_BYTES: u8 = 5;
const T_NONE: u8 = 6;
const T_SOME: u8 = 7;
const T_SEQ: u8 = 8;
const T_SET: u8 = 9;
const T_QUESTION: u8 = 10;
const T_UNIT: u8 = 11;

/// One rule for what an integer is, shared by questions and by answers (`canon.rs`): a sign byte
/// (1 only for a negative value, so zero has one spelling) and the magnitude as 16 big-endian
/// bytes. `5u8`, `5i64` and `5u128` are one value and one encoding; the Rust type an integer
/// happens to be stored in is not part of what it says.
pub(crate) fn int_bytes(negative: bool, magnitude: u128) -> [u8; 17] {
    let mut out = [0u8; 17];
    out[0] = negative as u8;
    out[1..].copy_from_slice(&magnitude.to_be_bytes());
    out
}

pub(crate) fn int_bytes_signed(v: i128) -> [u8; 17] {
    int_bytes(v < 0, v.unsigned_abs())
}

/// A value with one canonical byte encoding, and therefore one [`QuestionId`] when it is a
/// question.
///
/// Nobody writes this by hand. `#[derive(Encode)]` (plain values) and `#[derive(Question)]`
/// (questions) write every field, in declaration order, with that field's own encoding, so a
/// field cannot be forgotten and an optional field cannot collide with its neighbour. The
/// encoding is injective: every value is type-tagged and length-prefixed, so `("ab", "c")` and
/// `("a", "bc")` never collide, and a list is never mistaken for a set.
///
/// What is encodable: text, byte arrays (`[u8; N]`), integers of any width (by value: see below), `bool`, `Option`, `Vec` (an
/// ordered list), `BTreeSet` (a set) and `BTreeMap` (a set of pairs), pairs, ids, and any type that
/// derives `Encode` or `Question`. A set is its type, not a flag on a list: a `BTreeSet` has already dropped repeats and
/// fixed an order when it was built, so the value your function reads is exactly the value the id was made from. There is deliberately no
/// float (NaN, signed zero and shortest-print are three identities for "the same number"): use
/// an integer in a fixed unit or a string you normalised. A field of a type that is not
/// encodable does not compile:
///
/// ```compile_fail
/// #[derive(attest::Question)]
/// #[question(kind = "example.price.v1", output = ())]
/// struct Price { dollars: f64 }
/// ```
///
/// Normalise at construction, not here: two spellings of one logical question must become the
/// same Rust value *before* they get here.
///
/// ```
/// use attest::{Question, QuestionId};
///
/// #[derive(Question)]
/// #[question(kind = "example.pair.v1", output = ())]
/// struct Pair { left: String, right: String }
///
/// let a = QuestionId::from_question(&Pair { left: "ab".into(), right: "c".into() });
/// let b = QuestionId::from_question(&Pair { left: "a".into(), right: "bc".into() });
/// assert_ne!(a, b);
/// ```
///
/// Implementing it by hand is refused: the trait is sealed.
///
/// ```compile_fail
/// struct Mine;
/// impl attest::Encode for Mine {
///     fn __encode(&self, _: &mut attest::__private::Encoder) {}
/// }
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` has no canonical encoding, so it cannot be part of a question",
    label = "not encodable",
    note = "encodable: text, integers, bool, byte arrays, Option, Vec, BTreeSet, BTreeMap, pairs, ids, and types that derive Encode or Question; floats are not (write an integer in a fixed unit or a string); a HashSet or HashMap is not (use a BTreeSet or BTreeMap); a field that holds another answer (an Attestation) is marked #[question(upstream, about = ...)] and a Versioned is marked #[question(state)]"
)]
pub trait Encode: Sealed<tag::Encode> {
    #[doc(hidden)]
    fn __encode(&self, e: &mut Encoder);
}

/// A question: a struct that derives `Question` and names itself and its answer type with
/// `#[question(kind = "example.thing.v1", output = AnswerType)]`.
///
/// The kind keeps equal bytes of different types from sharing an id. Put a version in it and
/// bump it when the fields change shape: a new kind means new ids, so stored answers miss and
/// are re-asked instead of being matched against a different encoding. Lowercase, in NFC and in one script,
/// letters, digits and `. _ - :` (the same standard checks as an attestor's name, made when the derive
/// expands), so a kind with a space, an invisible character or a lookalike letter does not compile.
///
/// Every field is part of the question unless it is marked as what the answer *rests on*:
///
/// * `#[question(upstream, about = ...)]` - an [`Attestation`](crate::Attestation)
///   (or an `Option`/`Vec` of them): another answer this one is made on top of, and the question
///   the answer must be about, written from this question's own fields and checked wherever the
///   question is turned into an id (a question that holds an answer about anything else has no id).
///   Which field
///   holds it is on the record: two fields of one type that trade answers, a `Vec` in another
///   order, an `Option` that moves to the other slot, are each a changed basis. An
///   [`AnswerSet`](crate::AnswerSet) is a set of answers: which is which, and how many, does not
///   matter (the two sides of a symmetric comparison), and it is built already in order and
///   without repeats.
/// * `#[question(state)]` - a [`Versioned`](crate::Versioned): something read from outside, at a
///   version.
///
/// A question needs at least one field that is part of it when it has a field it rests on: a
/// question that is only upstream answers would have one id for every instance, so one stored
/// row would stand for all of them. That does not compile:
///
/// ```compile_fail
/// # #[derive(attest::Question, Clone)] #[question(kind = "example.doc.v1", output = String)] struct Doc(String);
/// #[derive(attest::Question)]
/// #[question(kind = "example.adjudicate.v1", output = ())]
/// struct Adjudicate {
///     #[question(upstream, about = Doc("d".into()))] model: attest::Attestation<Doc, String>,
///     #[question(upstream, about = Doc("d".into()))] person: attest::Attestation<Doc, String>,
/// }
/// ```
///
/// An upstream field must say what its answer is about. Without it the question does not compile, and with
/// a question of the wrong type the compiler says so:
///
/// ```compile_fail
/// # #[derive(attest::Question)] #[question(kind = "example.doc.v1", output = String)] struct Doc(String);
/// #[derive(attest::Question)]
/// #[question(kind = "example.proofread.v1", output = ())]
/// struct Proofread { doc: String, #[question(upstream)] translation: attest::Attestation<Doc, String> }
/// ```
///
/// ```compile_fail
/// # #[derive(attest::Question)] #[question(kind = "example.doc.v1", output = String)] struct Doc(String);
/// #[derive(attest::Question)]
/// #[question(kind = "example.proofread.v1", output = ())]
/// struct Proofread {
///     doc: String,
///     // a `String` is not the question the translation answers
///     #[question(upstream, about = self.doc.clone())] translation: attest::Attestation<Doc, String>,
/// }
/// ```
///
/// A collection is its type. A `Vec` is an ordered list that keeps its repeats. A `BTreeSet<T>`
/// is a set: order and repeats mean nothing, and the set has already dropped them by the time the
/// question is built, so your function reads exactly what the id was made from. A `BTreeMap<K, V>`
/// is a set of `(K, V)` pairs. Where repeats do matter (two lines of flour are not one), say the
/// count: a `BTreeMap<item, u64>`. The same holds on a field of a `derive(Encode)` struct. (There
/// used to be a `#[question(set)]` flag on a `Vec`: the id ignored the order and the repeats while the
/// function was still handed them, so a stored row was served as current for a different list.
/// The flag is a compile error now.)
///
/// ```compile_fail
/// #[derive(attest::Question)]
/// #[question(kind = "example.tagged.v1", output = ())]
/// struct Tagged { text: String, #[question(set)] tags: Vec<String> }
/// ```
///
/// A `HashSet` or a `HashMap` is not encodable: its order differs from one process to the next, so
/// a function that reads it can answer differently for one id.
///
/// ```compile_fail
/// #[derive(attest::Question)]
/// #[question(kind = "example.tagged.v1", output = ())]
/// struct Tagged { text: String, tags: std::collections::HashSet<String> }
/// ```
///
/// A question is a value, not a record: edit its text and it is a different question with a
/// different id. If your things have a stable identity and get edited, keep that identity in
/// your own column and let this id be "the content as of the last look".
///
/// Two questions in one module with one kind do not compile (they would share ids). Across
/// modules and crates nothing can see the clash from inside Rust, so a kind starts with the name
/// of the code that owns it (`billing.invoice.v1`) and a reviewer reads a new kind against the tree (a
/// storing crate keys by typed columns, one table per question, so nothing else depends on the clash being scanned):
///
/// ```compile_fail
/// use attest::Question;
/// #[derive(Question)] #[question(kind = "example.q.v1", output = ())] struct A(String);
/// #[derive(Question)] #[question(kind = "example.q.v1", output = ())] struct B(String);
/// ```
///
/// and a malformed kind is a compile error, not a runtime surprise:
///
/// ```compile_fail
/// #[derive(attest::Question)]
/// #[question(kind = "Not A Kind", output = ())]
/// struct A(String);
/// ```
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not a question",
    label = "derive Question on it",
    note = "#[derive(Question)] #[question(kind = \"example.thing.v1\")] struct ...; a hand-written impl is refused"
)]
pub trait Question: Encode + Sealed<tag::Question> {
    /// The name of this question type.
    const KIND: &'static str;
    /// The type of the answer to this question. An attestor is built for exactly this type, so one question is never
    /// answered as `Cents` by one attestor and as `Dollars` by another. The id does not hold it: if what `Output`
    /// MEANS changes while its JSON stays the same, bump the attestor's version (and the version of any table that stores it).
    type Output: Serialize + DeserializeOwned + PartialEq;
}

/// Sink for the canonical encoding. Only the library can make one, so `__encode` cannot be
/// called with a hand-built buffer.
#[doc(hidden)]
pub struct Encoder {
    buf: Vec<u8>,
    basis: Basis,
    /// The first held answer found to be about something other than what the question says. Not part of
    /// the bytes: it is why the question cannot be asked at all.
    wrong: Option<WrongQuestion>,
}

impl Encoder {
    pub(crate) fn new() -> Self {
        Encoder { buf: Vec::new(), basis: Basis::default(), wrong: None }
    }

    pub(crate) fn flag(&mut self, w: WrongQuestion) {
        self.wrong.get_or_insert(w);
    }

    /// What a sub-encoder collected, filed under `seg` when it is a position (a field, `[i]`, `{digest}`).
    fn absorb(&mut self, basis: Basis, wrong: Option<WrongQuestion>, seg: Option<&str>) {
        match seg {
            Some(seg) => {
                self.basis.merge(basis.under(seg));
                if let Some(w) = wrong {
                    self.flag(w.under(seg));
                }
            }
            None => {
                self.basis.merge(basis);
                if let Some(w) = wrong {
                    self.flag(w);
                }
            }
        }
    }

    pub(crate) fn finish(self) -> [u8; 32] {
        let out = Sha256::digest(&self.buf);
        let mut d = [0u8; 32];
        d.copy_from_slice(&out);
        d
    }

    pub(crate) fn take_basis(&mut self) -> Basis {
        std::mem::take(&mut self.basis)
    }

    pub(crate) fn take_wrong(&mut self) -> Option<WrongQuestion> {
        self.wrong.take()
    }

    /// Run `f` on this encoder, and file whatever basis it collects under `seg` (a position in a
    /// pair): where an answer was held is part of what the answer rests on.
    fn at(&mut self, seg: &str, f: impl FnOnce(&mut Encoder)) {
        let outer = std::mem::take(&mut self.basis);
        let outer_wrong = self.wrong.take();
        f(self);
        let inner = std::mem::replace(&mut self.basis, outer);
        let inner_wrong = std::mem::replace(&mut self.wrong, outer_wrong);
        self.absorb(inner, inner_wrong, Some(seg));
    }

    fn len_prefixed(&mut self, tag: u8, bytes: &[u8]) {
        self.buf.push(tag);
        self.buf.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        self.buf.extend_from_slice(bytes);
    }

    fn framed(&mut self, bytes: &[u8]) {
        self.buf.extend_from_slice(&(bytes.len() as u64).to_be_bytes());
        self.buf.extend_from_slice(bytes);
    }

    pub(crate) fn str(&mut self, v: &str) {
        self.len_prefixed(T_STR, v.as_bytes());
    }

    pub(crate) fn u64(&mut self, v: u64) {
        self.int(int_bytes(false, u128::from(v)));
    }

    fn int(&mut self, bytes: [u8; 17]) {
        self.buf.push(T_INT);
        self.buf.extend_from_slice(&bytes);
    }

    fn bool(&mut self, v: bool) {
        self.buf.push(T_BOOL);
        self.buf.push(v as u8);
    }

    pub(crate) fn bytes(&mut self, v: &[u8]) {
        self.len_prefixed(T_BYTES, v);
    }

    /// A variant's name, written before its fields so the name is part of what the id hashes.
    #[doc(hidden)]
    pub fn name(&mut self, n: &str) {
        self.str(n);
    }

    /// The fields of a struct or a variant: each is written as its NAME and then its value, and
    /// the entries are ordered by name, exactly as `canon.rs` orders the fields of an answer. So
    /// two fields cannot swap meaning without the id moving, and reordering them in the source
    /// (a harmless refactor) does not re-ask anything.
    #[doc(hidden)]
    pub fn record(&mut self, build: impl FnOnce(&mut Record<'_>)) {
        let mut r = Record { outer: self, entries: Vec::new() };
        build(&mut r);
        let mut entries = std::mem::take(&mut r.entries);
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, bytes) in entries {
            self.str(&name);
            self.buf.extend_from_slice(&bytes);
        }
    }

    /// A question inside a field or another question. Its kind and body travel with it, so a
    /// nested value cannot be mistaken for a differently-typed one with the same bytes, and
    /// what it rests on is added to the enclosing basis: nesting cannot drop a basis.
    #[doc(hidden)]
    pub fn nested(&mut self, kind: &str, f: impl FnOnce(&mut Encoder)) {
        let mut sub = Encoder::new();
        f(&mut sub);
        let (basis, wrong) = (std::mem::take(&mut sub.basis), sub.wrong.take());
        self.absorb(basis, wrong, None);
        self.buf.push(T_QUESTION);
        self.buf.extend_from_slice(&(kind.len() as u64).to_be_bytes());
        self.buf.extend_from_slice(kind.as_bytes());
        self.buf.extend_from_slice(&(sub.buf.len() as u64).to_be_bytes());
        self.buf.extend_from_slice(&sub.buf);
    }

    fn option<T>(&mut self, v: Option<T>, f: impl FnOnce(T, &mut Encoder)) {
        match v {
            None => self.buf.push(T_NONE),
            Some(x) => {
                self.buf.push(T_SOME);
                let mut sub = Encoder::new();
                f(x, &mut sub);
                let (basis, wrong) = (std::mem::take(&mut sub.basis), sub.wrong.take());
                self.absorb(basis, wrong, None);
                self.framed(&sub.buf);
            }
        }
    }

    fn seq<T>(&mut self, items: impl IntoIterator<Item = T>, mut f: impl FnMut(T, &mut Encoder)) {
        let mut body = Encoder::new();
        let mut n: u64 = 0;
        for item in items {
            let mut sub = Encoder::new();
            f(item, &mut sub);
            // Only an element that carries a basis needs a path, so a long list of plain values allocates nothing here.
            if !sub.basis.is_empty() || sub.wrong.is_some() {
                let (basis, wrong) = (std::mem::take(&mut sub.basis), sub.wrong.take());
                self.absorb(basis, wrong, Some(&format!("[{n}]")));
            }
            body.framed(&sub.buf);
            n += 1;
        }
        self.buf.push(T_SEQ);
        self.buf.extend_from_slice(&n.to_be_bytes());
        self.buf.extend_from_slice(&body.buf);
    }

    /// The elements of a collection that is already a set (a `BTreeSet`, a `BTreeMap`): sorted so
    /// the bytes do not depend on the collection's own order, and NOT deduplicated. The collection
    /// decided what is one element, and a function that reads it sees that many; collapsing two of
    /// them here would give the id fewer elements than the function read.
    fn distinct<T>(&mut self, items: impl IntoIterator<Item = T>, mut f: impl FnMut(T, &mut Encoder)) {
        let mut encoded = self.encode_each(items, &mut f);
        encoded.sort();
        self.buf.push(T_SET);
        self.buf.extend_from_slice(&(encoded.len() as u64).to_be_bytes());
        for e in &encoded {
            self.framed(e);
        }
    }

    /// Each element of a set is addressed by its own content, not its position: the order of a set
    /// is not part of it, but which answer an element rests on is.
    fn encode_each<T>(&mut self, items: impl IntoIterator<Item = T>, f: &mut impl FnMut(T, &mut Encoder)) -> Vec<Vec<u8>> {
        let mut out = Vec::new();
        for item in items {
            let mut sub = Encoder::new();
            f(item, &mut sub);
            if !sub.basis.is_empty() || sub.wrong.is_some() {
                let mut at = String::from("{");
                for b in Sha256::digest(&sub.buf) {
                    at.push_str(&format!("{b:02x}"));
                }
                at.push('}');
                let (basis, wrong) = (std::mem::take(&mut sub.basis), sub.wrong.take());
                self.absorb(basis, wrong, Some(&at));
            }
            out.push(sub.buf);
        }
        out
    }
}

/// The entries of one [`Encoder::record`]. Only the derives touch it.
#[doc(hidden)]
pub struct Record<'a> {
    outer: &'a mut Encoder,
    entries: Vec<(String, Vec<u8>)>,
}

impl Record<'_> {
    /// A field of the question: its name and its value.
    #[doc(hidden)]
    pub fn field(&mut self, name: &str, write: impl FnOnce(&mut Encoder)) {
        let mut sub = Encoder::new();
        write(&mut sub);
        let (basis, wrong) = (std::mem::take(&mut sub.basis), sub.wrong.take());
        self.outer.absorb(basis, wrong, Some(name));
        self.entries.push((name.to_owned(), sub.buf));
    }

    /// A field marked `#[question(upstream, about = ...)]`: part of the basis, not of the id, and filed under
    /// the field's name. (The name is not in the id, so the id of a question does not move when
    /// the world does; it is in the basis, so two fields cannot trade answers unseen.) What the held answer
    /// is about is checked against what the question says, here, so no question that holds an answer about
    /// the wrong thing has an id, a basis or an answer.
    #[doc(hidden)]
    pub fn rest<R: Rests, E: Expect<R>>(&mut self, name: &str, r: &R, about: &E) {
        let mut links = Vec::new();
        r.__links(name, &mut links);
        for l in links {
            self.outer.basis.push_link(l);
        }
        about.__check(r, name, self.outer);
    }

    /// A field marked `#[question(state)]`: part of the basis, not of the id, filed under the
    /// field's name together with whatever the state's value itself rests on.
    #[doc(hidden)]
    pub fn state<T>(&mut self, name: &str, v: &crate::basis::Versioned<T>) {
        v.rests_at(name, &mut self.outer.basis);
        if let Some(w) = v.wrong() {
            self.outer.flag(w.clone().under(name));
        }
    }
}

macro_rules! encode_via {
    ($ty:ty, |$s:ident, $e:ident| $body:expr) => {
        impl Sealed<tag::Encode> for $ty {}
        impl Encode for $ty {
            fn __encode(&self, $e: &mut Encoder) {
                let $s = self;
                $body
            }
        }
    };
}

encode_via!(str, |s, e| e.str(s));
encode_via!(String, |s, e| e.str(s));
encode_via!(bool, |s, e| e.bool(*s));
encode_via!(u8, |s, e| e.int(int_bytes(false, u128::from(*s))));
encode_via!(u16, |s, e| e.int(int_bytes(false, u128::from(*s))));
encode_via!(u32, |s, e| e.int(int_bytes(false, u128::from(*s))));
encode_via!(u64, |s, e| e.int(int_bytes(false, u128::from(*s))));
encode_via!(u128, |s, e| e.int(int_bytes(false, *s)));
encode_via!(usize, |s, e| e.int(int_bytes(false, *s as u128)));
encode_via!(i8, |s, e| e.int(int_bytes_signed(i128::from(*s))));
encode_via!(i16, |s, e| e.int(int_bytes_signed(i128::from(*s))));
encode_via!(i32, |s, e| e.int(int_bytes_signed(i128::from(*s))));
encode_via!(i64, |s, e| e.int(int_bytes_signed(i128::from(*s))));
encode_via!(i128, |s, e| e.int(int_bytes_signed(*s)));
encode_via!(isize, |s, e| e.int(int_bytes_signed(*s as i128)));

impl<T: Encode + ?Sized> Sealed<tag::Encode> for &T {}
impl<T: Encode + ?Sized> Encode for &T {
    fn __encode(&self, e: &mut Encoder) {
        (**self).__encode(e)
    }
}

// "Nothing": for a `Versioned` whose only content is its version. Its own tag: `()` and `None`
// are different values and must not share a byte.
impl Sealed<tag::Encode> for () {}
impl Encode for () {
    fn __encode(&self, e: &mut Encoder) {
        e.buf.push(T_UNIT);
    }
}

impl<const N: usize> Sealed<tag::Encode> for [u8; N] {}
impl<const N: usize> Encode for [u8; N] {
    fn __encode(&self, e: &mut Encoder) {
        e.bytes(self)
    }
}

impl<T: Encode> Sealed<tag::Encode> for Option<T> {}
impl<T: Encode> Encode for Option<T> {
    fn __encode(&self, e: &mut Encoder) {
        e.option(self.as_ref(), |x, e| x.__encode(e))
    }
}

impl<T: Encode> Sealed<tag::Encode> for [T] {}
impl<T: Encode> Encode for [T] {
    fn __encode(&self, e: &mut Encoder) {
        e.seq(self, |x, e| x.__encode(e))
    }
}

impl<T: Encode> Sealed<tag::Encode> for Vec<T> {}
impl<T: Encode> Encode for Vec<T> {
    fn __encode(&self, e: &mut Encoder) {
        self.as_slice().__encode(e)
    }
}

impl<T: Encode> Sealed<tag::Encode> for BTreeSet<T> {}
impl<T: Encode> Encode for BTreeSet<T> {
    fn __encode(&self, e: &mut Encoder) {
        e.distinct(self.iter(), |x, e| x.__encode(e))
    }
}

// A map is a set of pairs: its keys are already distinct, and a function that looks a key up reads
// the very map the id was made from.
impl<K: Encode, V: Encode> Sealed<tag::Encode> for BTreeMap<K, V> {}
impl<K: Encode, V: Encode> Encode for BTreeMap<K, V> {
    fn __encode(&self, e: &mut Encoder) {
        e.distinct(self.iter(), |x, e| x.__encode(e))
    }
}

impl<A: Encode, B: Encode> Sealed<tag::Encode> for (A, B) {}
impl<A: Encode, B: Encode> Encode for (A, B) {
    fn __encode(&self, e: &mut Encoder) {
        e.at("0", |e| self.0.__encode(e));
        e.at("1", |e| self.1.__encode(e));
    }
}

/// The identity of exactly one question: SHA-256 over the canonical encoding (see [`Encode`]),
/// domain-separated by the question's kind.
///
/// Printed as `in1:<64 hex>`. The `1` is the derivation version; it is frozen, and a future
/// derivation would print a different prefix so the two can never be equal.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct QuestionId([u8; 32]);

/// The id of a question and what it rests on, in one pass. `Err` when a held answer is about something
/// other than what the question says (see `#[question(upstream, about = ...)]`): such a question has no id.
pub(crate) fn prepare<T: Question>(value: &T) -> Result<(QuestionId, Basis), WrongQuestion> {
    let mut e = Encoder::new();
    e.str(QUESTION_DOMAIN);
    value.__encode(&mut e);
    if let Some(w) = e.take_wrong() {
        return Err(w);
    }
    let basis = std::mem::take(&mut e.basis).normalised();
    Ok((QuestionId(e.finish()), basis))
}

impl QuestionId {
    /// Derive the id of `value`. Equal questions give equal ids on every machine and every
    /// library version that keeps derivation `1`. `Err` when the question holds an answer that is about
    /// something other than what its `about` says: a question like that has no id, so there is no key to
    /// look a row up by and nothing to pay for.
    pub fn from_question<T: Question>(value: &T) -> Result<QuestionId, WrongQuestion> {
        prepare(value).map(|(id, _)| id)
    }

    pub(crate) fn from_encoder(e: Encoder) -> QuestionId {
        QuestionId(e.finish())
    }

    pub(crate) fn parse(s: &str) -> Result<QuestionId, &'static str> {
        let hex = s.strip_prefix("in1:").ok_or("question id: unsupported derivation prefix")?;
        Ok(QuestionId(decode_hex(hex)?))
    }
}

impl Sealed<tag::Encode> for QuestionId {}
impl Encode for QuestionId {
    fn __encode(&self, e: &mut Encoder) {
        e.bytes(&self.0)
    }
}

impl Sealed<tag::Encode> for AttestorId {}
impl Encode for AttestorId {
    fn __encode(&self, e: &mut Encoder) {
        e.str(&self.to_string())
    }
}

impl fmt::Display for QuestionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("in1:")?;
        write_hex(f, &self.0)
    }
}

impl fmt::Debug for QuestionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "QuestionId({self})")
    }
}

pub(crate) fn write_hex(f: &mut fmt::Formatter<'_>, bytes: &[u8; 32]) -> fmt::Result {
    for b in bytes {
        write!(f, "{b:02x}")?;
    }
    Ok(())
}

pub(crate) fn decode_hex(s: &str) -> Result<[u8; 32], &'static str> {
    let b = s.as_bytes();
    if b.len() != 64 {
        return Err("id: digest must be 64 lowercase hex characters");
    }
    fn nib(c: u8) -> Result<u8, &'static str> {
        match c {
            b'0'..=b'9' => Ok(c - b'0'),
            b'a'..=b'f' => Ok(c - b'a' + 10),
            _ => Err("id: digest must be 64 lowercase hex characters"),
        }
    }
    let mut out = [0u8; 32];
    for (slot, pair) in out.iter_mut().zip(b.chunks_exact(2)) {
        let &[hi, lo] = pair else { return Err("id: digest must be 64 lowercase hex characters") };
        *slot = (nib(hi)? << 4) | nib(lo)?;
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, reason = "unit tests assert by panicking")]
    use super::*;
    use crate::{Encode as DeriveEncode, Question as DeriveInput};
    use std::collections::{BTreeMap, BTreeSet};

    #[derive(DeriveInput)]
    #[question(kind = "t.item.v1", output = ())]
    struct Item(String);

    #[derive(DeriveInput)]
    #[question(kind = "t.other.v1", output = ())]
    struct Other(String);

    #[derive(DeriveInput)]
    #[question(kind = "t.set.v1", output = ())]
    struct AsSet {
        items: BTreeSet<String>,
    }

    // Same kind as `AsSet` on purpose, to compare bytes; a second module because two questions
    // with one kind in one module do not compile (that is the point of the trap).
    mod seq {
        #[derive(crate::Question)]
        #[question(kind = "t.set.v1", output = ())]
        pub(crate) struct AsSeq {
            pub items: Vec<String>,
        }
    }
    use seq::AsSeq;

    #[derive(DeriveInput)]
    #[question(kind = "t.counted.v1", output = ())]
    struct Counted {
        items: BTreeMap<String, u64>,
    }

    fn strings(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    fn set(xs: &[&str]) -> BTreeSet<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn kind_separates_equal_bytes() {
        assert_ne!(QuestionId::from_question(&Item("x".into())), QuestionId::from_question(&Other("x".into())));
    }

    #[test]
    fn set_ignores_order_and_duplicates_seq_does_not() {
        assert_eq!(QuestionId::from_question(&AsSet { items: set(&["a", "b"]) }), QuestionId::from_question(&AsSet { items: set(&["b", "a", "a"]) }));
        assert_ne!(QuestionId::from_question(&AsSeq { items: strings(&["a", "b"]) }), QuestionId::from_question(&AsSeq { items: strings(&["b", "a"]) }));
        assert_ne!(QuestionId::from_question(&AsSet { items: set(&["a"]) }), QuestionId::from_question(&AsSeq { items: strings(&["a"]) }));
    }

    // The old bug: `#[question(set)]` on a `Vec` gave `[a, b]` and `[b, a, a]` one id while a function
    // was handed each `Vec` as built, so it could answer them differently and the row of one was
    // served as current for the other. A set is now the collection that has already dropped the
    // repeats and fixed the order, so what the function reads and what the id hashed are one value.
    #[test]
    fn what_a_function_reads_is_what_the_id_was_made_from() {
        let (ab, baa) = (AsSet { items: set(&["a", "b"]) }, AsSet { items: set(&["b", "a", "a"]) });
        assert_eq!(QuestionId::from_question(&ab), QuestionId::from_question(&baa));
        assert_eq!(ab.items, baa.items, "one id, one value");
        assert_eq!(baa.items.len(), 2);
        assert_eq!(baa.items.iter().next().map(String::as_str), Some("a"));
    }

    #[test]
    fn a_set_with_one_more_element_is_another_question() {
        assert_ne!(QuestionId::from_question(&AsSet { items: set(&["a"]) }), QuestionId::from_question(&AsSet { items: set(&["a", "b"]) }));
    }

    #[test]
    fn golden_question_id_is_frozen() {
        // Cross-checked against an independent SHA-256 of the documented byte layout.
        // If this fails, every stored answer in the world just went stale.
        assert_eq!(
            QuestionId::from_question(&Item("hello".into())).unwrap().to_string(),
            "in1:e8e013f781258e76ec9e77204687e7a3ac1057e478a0b9104447a396105f52ca"
        );
    }

    #[test]
    fn golden_set_of_strings_is_frozen() {
        assert_eq!(
            QuestionId::from_question(&AsSet { items: set(&["b", "a", "a"]) }).unwrap().to_string(),
            "in1:879658f7fec854961bfe4525e8be37f4661bdce588fd1e7c05f7f5477b7d752d"
        );
    }

    #[derive(DeriveInput)]
    #[question(kind = "t.num.v1", output = ())]
    struct Num32(u32);

    // Same kind as `Num32` on purpose, to compare bytes; one module each, because two questions with one kind
    // in one module do not compile.
    macro_rules! num_in_module {
        ($m:ident, $t:ty) => {
            mod $m {
                #[derive(crate::Question)]
                #[question(kind = "t.num.v1", output = ())]
                pub(crate) struct Num(pub(crate) $t);
            }
        };
    }
    num_in_module!(as_i64, i64);
    num_in_module!(as_u128, u128);
    num_in_module!(as_u8, u8);

    #[test]
    fn an_integer_is_its_value_and_not_its_rust_type() {
        let five = QuestionId::from_question(&Num32(5)).unwrap();
        assert_eq!(five, QuestionId::from_question(&as_i64::Num(5)).unwrap());
        assert_eq!(five, QuestionId::from_question(&as_u128::Num(5)).unwrap());
        assert_eq!(five, QuestionId::from_question(&as_u8::Num(5)).unwrap());
        assert_ne!(five, QuestionId::from_question(&as_i64::Num(-5)).unwrap());
        assert_eq!(QuestionId::from_question(&as_i64::Num(0)), QuestionId::from_question(&Num32(0)));
    }

    #[test]
    fn golden_integer_ids_are_frozen() {
        // Cross-checked against evidence/golden_layout.py (sign byte + 16-byte magnitude).
        assert_eq!(QuestionId::from_question(&Num32(5)).unwrap().to_string(), "in1:46f32edc10a286edb308476a72aac72636f722b94677ea998ce1ba3ab34c320e");
        assert_eq!(QuestionId::from_question(&as_i64::Num(-5)).unwrap().to_string(), "in1:319a0e9be55c89a2382b63aa6462cc3dd30b51e6834455d6889b4102b6dd9196");
    }

    #[test]
    fn questions_end_an_integer_in_the_same_bytes_answers_do() {
        for v in [0i128, 7, -7, i64::MIN as i128, u64::MAX as i128, i128::MIN, i128::MAX] {
            let mut e = Encoder::new();
            e.int(int_bytes_signed(v));
            assert_eq!(&e.buf[1..], &int_bytes_signed(v)[..]);
        }
    }

    #[derive(DeriveEncode)]
    struct Line {
        name: String,
        grams: u64,
    }

    #[derive(DeriveEncode)]
    enum Shape {
        Rect { w: u64, h: u64 },
        Dot,
    }

    #[derive(DeriveInput)]
    #[question(kind = "t.line.v1", output = ())]
    struct HoldsLine {
        line: Line,
    }

    #[derive(DeriveInput)]
    #[question(kind = "t.shape.v1", output = ())]
    struct HoldsShape {
        shape: Shape,
        tail: Vec<Shape>,
    }

    #[test]
    fn golden_derived_value_and_enum_ids_are_frozen() {
        // Cross-checked against evidence/golden_layout.py: a derived value is nested under its module path and type name, an enum
        // under those and then the variant's, every field under its own name, ordered by name.
        assert_eq!(
            QuestionId::from_question(&HoldsLine { line: Line { name: "flour".into(), grams: 5 } }).unwrap().to_string(),
            "in1:4c46322e6875ebdcdfebee1d12ba7b8209b2babf3df0b95c366d1ecd29e1a959"
        );
        assert_eq!(
            QuestionId::from_question(&HoldsShape { shape: Shape::Rect { w: 2, h: 3 }, tail: vec![Shape::Dot] }).unwrap().to_string(),
            "in1:a014f7149281cdbd007e64022a3eb8d63b75e1d8d4c5f63a52961ecc220f5345"
        );
    }

    #[derive(DeriveInput)]
    #[question(kind = "t.pairs.v1", output = ())]
    struct Lines(Vec<Line>);

    #[test]
    fn elements_are_framed_so_fields_cannot_slide() {
        let l = |a: &str, b: &str| Line { name: a.into(), grams: b.len() as u64 };
        assert_ne!(QuestionId::from_question(&Lines(vec![l("ab", "c")])), QuestionId::from_question(&Lines(vec![l("a", "bc")])));
        assert_ne!(QuestionId::from_question(&Lines(vec![l("a", "b"), l("c", "d")])), QuestionId::from_question(&Lines(vec![l("a", "b")])));
    }

    #[test]
    fn a_counted_set_ignores_order_but_counts_repeats() {
        let c = |xs: &[(&str, u64)]| Counted { items: xs.iter().map(|(k, n)| (k.to_string(), *n)).collect() };
        assert_eq!(QuestionId::from_question(&c(&[("a", 1), ("b", 1)])), QuestionId::from_question(&c(&[("b", 1), ("a", 1)])));
        assert_ne!(QuestionId::from_question(&c(&[("a", 2)])), QuestionId::from_question(&c(&[("a", 1)])));
    }

    #[derive(DeriveInput)]
    #[question(kind = "t.opt.v1", output = ())]
    struct Pair {
        left: Option<String>,
        right: Option<String>,
    }

    #[test]
    fn option_positions_cannot_collide() {
        // Used to be possible with a hand-written encode that wrote `if let Some`.
        let a = Pair { left: Some("x".into()), right: None };
        let b = Pair { left: None, right: Some("x".into()) };
        assert_ne!(QuestionId::from_question(&a), QuestionId::from_question(&b));
        assert_ne!(QuestionId::from_question(&Pair { left: None, right: None }), QuestionId::from_question(&Pair { left: Some("".into()), right: None }));
    }

    // The same kind with the fields' meanings swapped: V1's `from` is V2's `to`. Two modules, one kind, on purpose.
    mod v1 {
        #[derive(crate::Question)]
        #[question(kind = "t.route.v1", output = ())]
        pub(crate) struct Route {
            pub from: String,
            pub to: String,
        }
    }
    mod v2 {
        #[derive(crate::Question)]
        #[question(kind = "t.route.v1", output = ())]
        pub(crate) struct Route {
            pub to: String,
            pub from: String,
        }
    }

    mod reordered {
        #[derive(crate::Question)]
        #[question(kind = "t.route.v1", output = ())]
        pub(crate) struct Route {
            pub to: String,
            pub from: String,
        }
    }

    #[test]
    fn reordering_the_fields_in_the_source_changes_nothing() {
        let a = v1::Route { from: "paris".into(), to: "rome".into() };
        let b = reordered::Route { to: "rome".into(), from: "paris".into() };
        assert_eq!(QuestionId::from_question(&a), QuestionId::from_question(&b));
    }

    #[test]
    fn the_names_of_fields_are_in_the_id() {
        // Same field order, same kind, same bytes in each position: the question swapped meaning. It must not be the same id.
        let a = v1::Route { from: "paris".into(), to: "rome".into() };
        let b = v2::Route { to: "paris".into(), from: "rome".into() };
        assert_ne!(QuestionId::from_question(&a), QuestionId::from_question(&b));
    }

    mod cents {
        #[derive(crate::Encode)]
        pub(crate) struct Money(pub(crate) u64);
        #[derive(crate::Question)]
        #[question(kind = "t.price.v1", output = ())]
        pub(crate) struct Price {
            pub amount: Money,
        }
    }
    mod dollars {
        #[derive(crate::Encode)]
        pub(crate) struct Dollars(pub(crate) u64);
        #[derive(crate::Question)]
        #[question(kind = "t.price.v1", output = ())]
        pub(crate) struct Price {
            pub amount: Dollars,
        }
    }

    #[test]
    fn the_name_of_a_plain_value_type_is_in_the_id() {
        assert_ne!(QuestionId::from_question(&cents::Price { amount: cents::Money(500) }), QuestionId::from_question(&dollars::Price { amount: dollars::Dollars(500) }));
    }

    #[derive(DeriveEncode)]
    enum Severity {
        Low,
        High,
        Other { note: String },
    }
    #[derive(DeriveInput)]
    #[question(kind = "t.sev.v1", output = ())]
    struct Rated {
        severity: Severity,
    }

    #[test]
    fn enum_variants_are_different_values_and_the_variant_name_is_the_identity() {
        let id = |s| QuestionId::from_question(&Rated { severity: s }).unwrap();
        assert_ne!(id(Severity::Low), id(Severity::High));
        assert_ne!(id(Severity::Other { note: "Low".into() }), id(Severity::Low));
        assert_eq!(id(Severity::Other { note: "x".into() }), id(Severity::Other { note: "x".into() }));
    }

    #[derive(DeriveInput)]
    #[question(kind = "t.tally.v1", output = ())]
    struct Tally {
        by_name: BTreeMap<String, u64>,
    }

    #[test]
    fn a_map_is_a_set_of_pairs_whatever_the_order_it_was_built_in() {
        let map = |pairs: &[(&str, u64)]| Tally { by_name: pairs.iter().map(|(k, v)| (k.to_string(), *v)).collect() };
        let a = map(&[("a", 1), ("b", 2), ("c", 3), ("d", 4)]);
        let b = map(&[("d", 4), ("c", 3), ("b", 2), ("a", 1)]);
        assert_eq!(QuestionId::from_question(&a), QuestionId::from_question(&b));
        assert_ne!(QuestionId::from_question(&a), QuestionId::from_question(&map(&[("a", 1), ("b", 2), ("c", 3), ("d", 5)])));
    }

    #[test]
    fn display_round_trips() {
        let id = QuestionId::from_question(&Item("hello".into())).unwrap();
        assert_eq!(QuestionId::parse(&id.to_string()).unwrap(), id);
    }

    #[test]
    fn unit_and_none_are_two_values() {
        let (mut a, mut b) = (Encoder::new(), Encoder::new());
        ().__encode(&mut a);
        None::<u8>.__encode(&mut b);
        assert_ne!(a.buf, b.buf);
    }

    mod usd {
        #[derive(crate::Encode)]
        pub(crate) struct Money(pub(crate) u64);
    }
    mod eur {
        #[derive(crate::Encode)]
        pub(crate) struct Money(pub(crate) u64);
    }
    #[derive(DeriveInput)]
    #[question(kind = "t.priced.v1", output = ())]
    struct Price<M: Encode> {
        amount: M,
    }

    #[test]
    fn two_modules_with_one_type_name_are_two_values() {
        assert_ne!(QuestionId::from_question(&Price { amount: usd::Money(500) }), QuestionId::from_question(&Price { amount: eur::Money(500) }));
    }
}
