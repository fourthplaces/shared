use crate::__private::{tag, Sealed};
use crate::attestation::{Attestation, WrongQuestion};
use crate::encoding::{decode_hex, prepare, write_hex, Encode, Encoder, Question, QuestionId};
use crate::identity::{ident, IdentityError, Role};
use core::fmt;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// A digest of an answer, so that an answer resting on another answer notices when that
/// answer *changed*, not only who gave it. Hash of a canonical encoding of the answer (map
/// entries sorted, struct fields keyed by name, integers by value, `-0.0` as `0.0`), so it does
/// not move with a `HashMap`'s iteration order, with the order fields are declared in, with
/// the Rust width an integer is stored in, or with which JSON features the build enables.
/// Printed `an1:<64 hex>`.
///
/// A declined answer is digested as a bare refusal (its hashed word is still `not_given`), whatever its `detail` says, so two
/// refusals are one *draw* of the model. What rests on a refusal still rests on its words (see
/// [`Link`]): a function that reads the `detail` of a refusal is a function of those words.
///
/// It is the one key for "which draw": two attestations with the same question and the same
/// attestor but different answers have different digests. A question about one specific
/// answer (a withdrawal, an approval) holds it as a field.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct AnswerDigest([u8; 32]);

// A hashed word: `NotGiven` is what the digest of a refusal was made from before the public variant was called `Declined`.
// Renaming it would move every stored digest, so it keeps the old word (`golden_answer_digests_are_frozen` guards it).
#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum Digested<'a, A> {
    Given(&'a A),
    NotGiven,
}

impl AnswerDigest {
    pub(crate) fn of<A: Serialize>(answer: &crate::Answer<A>) -> Result<AnswerDigest, crate::canon::Unrecordable> {
        let view = match answer {
            crate::Answer::Given(a) => Digested::Given(a),
            crate::Answer::Declined { .. } => Digested::NotGiven,
        };
        let bytes = crate::canon::to_bytes(&view)?;
        let mut h = Sha256::new();
        h.update(b"attest/answer/1");
        h.update(&bytes);
        Ok(AnswerDigest(h.finalize().into()))
    }

    pub(crate) fn parse(s: &str) -> Result<AnswerDigest, &'static str> {
        let hex = s.strip_prefix("an1:").ok_or("answer digest: unsupported derivation prefix")?;
        Ok(AnswerDigest(decode_hex(hex)?))
    }
}

impl fmt::Display for AnswerDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("an1:")?;
        write_hex(f, &self.0)
    }
}

impl fmt::Debug for AnswerDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "AnswerDigest({self})")
    }
}

impl Sealed<tag::Encode> for AnswerDigest {}
impl Encode for AnswerDigest {
    fn __encode(&self, e: &mut Encoder) {
        e.bytes(&self.0)
    }
}

/// `in1:ab12cd34` for a log line: the prefix and the first eight hex digits.
fn short(full: impl fmt::Display) -> String {
    let s = full.to_string();
    match s.split_once(':') {
        Some((head, hex)) if hex.len() > 8 => format!("{head}:{}", &hex[..8]),
        _ => s,
    }
}

/// One answer that another answer rests on, as a stored row remembers it: which question,
/// which role gave the answer, and (privately) exactly what it said. Untyped, because a row
/// read back from storage is a claim; the checked one is an [`Attestation`](crate::Attestation).
///
/// The role, not the attestor id, is what is remembered: a new version of the same role that
/// says the same thing leaves the link equal (early cutoff), and a different role that says the
/// same words does not.
///
/// It also remembers *where in the question* the answer was held (`before`, `ranked[1]`): two
/// fields of one type that swap their answers are a different question even though the same two
/// answers are still there. A link of an answer held in no question yet has an empty
/// path; the `Question` derive writes it.
///
/// When the answer was a refusal the link also remembers the refusal's *words*. A function can
/// read the `detail` of a refusal it rests on, and the digest of an answer deliberately leaves
/// the words out, so without this a reworded refusal would leave an answer current that was
/// computed from the old words. A given answer has no words, so a new version that says the same
/// thing still changes nothing below it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Link {
    path: String,
    question: QuestionId,
    role: Role,
    answer: AnswerDigest,
    refusal: Option<[u8; 32]>,
}

/// Preimage domain for the digest of a refusal's words. Frozen.
const REFUSAL_DOMAIN: &[u8] = b"attest/refusal/1";

impl Link {
    pub(crate) fn new<A>(question: QuestionId, role: Role, answer: AnswerDigest, said: &crate::Answer<A>) -> Link {
        let refusal = match said {
            crate::Answer::Given(_) => None,
            crate::Answer::Declined { detail } => {
                let mut h = Sha256::new();
                h.update(REFUSAL_DOMAIN);
                h.update(detail.as_bytes());
                Some(h.finalize().into())
            }
        };
        Link { path: String::new(), question, role, answer, refusal }
    }

    /// This link as held at `path` of a question.
    pub(crate) fn at(&self, path: &str) -> Link {
        Link { path: path.to_owned(), ..self.clone() }
    }

    /// The same answer by the same role about the same question, wherever it was held.
    fn same_answer(&self, o: &Link) -> bool {
        self.question == o.question && self.role == o.role && self.answer == o.answer && self.refusal == o.refusal
    }

    /// Which field of the question held it: `before`, `ranked[1]`, `claims{..}.evidence`.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The question the upstream answer was about.
    pub fn question(&self) -> &QuestionId {
        &self.question
    }

    /// The role that gave it.
    pub fn role(&self) -> &Role {
        &self.role
    }
}

impl fmt::Display for Link {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !self.path.is_empty() {
            write!(f, "{}: ", short_path(&self.path))?;
        }
        write!(f, "{} on {} said {}", self.role, short(self.question), short(self.answer))?;
        if let Some(words) = &self.refusal {
            write!(f, " in words {}", &HexOf(words).to_string()[..8])?;
        }
        Ok(())
    }
}

/// A path for a log line. A set element is addressed by a 64-hex digest of its content, which
/// is right for the comparison and unreadable in a log, so the digest is cut to eight.
fn short_path(path: &str) -> String {
    let mut out = String::new();
    let mut rest = path;
    while let Some(i) = rest.find('{') {
        let Some(j) = rest[i..].find('}') else { break };
        let (head, digest) = (&rest[..=i], &rest[i + 1..i + j]);
        out.push_str(head);
        out.push_str(digest.get(..8).unwrap_or(digest));
        rest = &rest[i + j..];
    }
    out.push_str(rest);
    out
}

/// What a question field marked `#[question(upstream, about = ...)]` must be: an
/// [`Attestation`](crate::Attestation) (or a reference to one, when the question only needs to notice
/// that the answer moved and should not own a copy), an [`AnswerSet`] of them, or an `Option` or `Vec`
/// of them. A `Vec` is ordered: the answer at position 0 is not the answer at position 1, and a repeat is
/// a position of its own. Where which is which, and how many, does not matter, use an `AnswerSet`. Sealed.
#[diagnostic::on_unimplemented(
    message = "`{Self}` is not something an answer can rest on",
    label = "not an Attestation",
    note = "rest on an `Attestation<Q, A>` (or a `&Attestation<Q, A>`), an `AnswerSet` of them, or an Option or Vec of them; a `Stored` row must pass `into_current` first. To hold a plain value (a number, a table) mark the field #[question(state)] and wrap it in Versioned"
)]
pub trait Rests: Sealed<tag::Rests> {
    /// The links this stands for, each stamped with the path it was held at (`path` for one,
    /// `path[i]` for the i-th of a `Vec`, or `path` for all of them in an `AnswerSet`).
    #[doc(hidden)]
    fn __links(&self, path: &str, out: &mut Vec<Link>);
}

impl<R: Rests> Sealed<tag::Rests> for &R {}
impl<R: Rests> Rests for &R {
    fn __links(&self, path: &str, out: &mut Vec<Link>) {
        (**self).__links(path, out);
    }
}

impl<R: Rests> Sealed<tag::Rests> for Option<R> {}
impl<R: Rests> Rests for Option<R> {
    fn __links(&self, path: &str, out: &mut Vec<Link>) {
        if let Some(r) = self {
            r.__links(path, out);
        }
    }
}

impl<R: Rests> Sealed<tag::Rests> for Vec<R> {}
impl<R: Rests> Rests for Vec<R> {
    fn __links(&self, path: &str, out: &mut Vec<Link>) {
        for (i, r) in self.iter().enumerate() {
            r.__links(&format!("{path}[{i}]"), out);
        }
    }
}

/// Something that names a question: the question itself, its [`QuestionId`], or `Question::named(..)`, which the
/// `Question` derive writes for every question that is not generic and takes the fields that are part of it
/// (not the ones it rests on), so naming a question does not mean building what it rests on. Sealed.
#[diagnostic::on_unimplemented(
    message = "`{Self}` does not name a question of the type the answer is about",
    label = "not a `{Q}`, its `QuestionId`, or `{Q}::named(..)`",
    note = "`about` is a question of the type the answer is about (`about = self.that_field`), its `QuestionId`, or the question named by its own fields (`about = Doc::named(self.page.clone())`)"
)]
#[doc(hidden)]
pub trait Names<Q: Question>: Sealed<tag::Expect> {
    /// The id of the question named, flagging `e` when it is itself malformed.
    #[doc(hidden)]
    fn __id(&self, path: &str, e: &mut Encoder) -> Option<QuestionId>;
}

impl<Q: Question> Sealed<tag::Expect> for Q {}
impl<Q: Question> Names<Q> for Q {
    fn __id(&self, path: &str, e: &mut Encoder) -> Option<QuestionId> {
        match prepare(self) {
            Ok((id, _)) => Some(id),
            Err(w) => {
                e.flag(w.under(path));
                None
            }
        }
    }
}

impl Sealed<tag::Expect> for QuestionId {}
impl<Q: Question> Names<Q> for QuestionId {
    fn __id(&self, _: &str, _: &mut Encoder) -> Option<QuestionId> {
        Some(*self)
    }
}

/// What `Question::named(..)` returns: the id of the question named by its own fields, or why it has none (one
/// of those fields is itself a question that holds an answer about the wrong thing). Nothing else can make one.
#[doc(hidden)]
pub struct Named<Q> {
    pub(crate) id: Result<QuestionId, WrongQuestion>,
    _of: core::marker::PhantomData<fn() -> Q>,
}

impl<Q: Question> Named<Q> {
    /// Written by the derive: `build` encodes the fields that are part of the question, as `Question::__encode` does.
    #[doc(hidden)]
    pub fn new(build: impl FnOnce(&mut Encoder)) -> Self {
        let mut e = Encoder::new();
        e.str(crate::encoding::QUESTION_DOMAIN);
        build(&mut e);
        let id = match e.take_wrong() {
            Some(w) => Err(w),
            None => Ok(QuestionId::from_encoder(e)),
        };
        Named { id, _of: core::marker::PhantomData }
    }
}

impl<Q: Question> Sealed<tag::Expect> for Named<Q> {}
impl<Q: Question> Names<Q> for Named<Q> {
    fn __id(&self, path: &str, e: &mut Encoder) -> Option<QuestionId> {
        match &self.id {
            Ok(id) => Some(*id),
            Err(w) => {
                e.flag(w.clone().under(path));
                None
            }
        }
    }
}

/// What a question says a held answer is about: the `about = ...` of an `upstream` field. The one spot that
/// relation is written, and the one spot it is checked: every id, basis and answer is made from a question that
/// passed it, so there is no way to hold an answer about the wrong thing and have the question asked. Sealed; a
/// caller only writes the expression.
///
/// * for an `Attestation<Q, A>`: something that names a `Q` ([`Names`]): the question itself, its [`QuestionId`], or
///   `Q::named(..)`;
/// * for an `Option` of answers: the same, which applies to the answer when there is one;
/// * for a `Vec` of answers: a `Vec` of them, one per position;
/// * for an [`AnswerSet`] of answers: a `Vec` of them, in any order.
#[diagnostic::on_unimplemented(
    message = "a question cannot say that the answer in this field is about `{Self}`",
    label = "not what the answer held here is about",
    note = "`about` is a question of the type the answer is about (`about = self.that_field`, or `Doc::named(self.page.clone())` from this question's fields), or a `QuestionId` the question carries; an Option's is the same; a Vec's or an AnswerSet's is a Vec of them"
)]
#[doc(hidden)]
pub trait Expect<R: Rests>: Sealed<tag::Expect> {
    /// Flag `e` when `held` is about something other than this.
    #[doc(hidden)]
    fn __check(&self, held: &R, path: &str, e: &mut Encoder);
    /// The ids of the questions this stands for.
    #[doc(hidden)]
    fn __ids(&self, path: &str, e: &mut Encoder, out: &mut Vec<QuestionId>);
}

impl<Q: Question, A, K: Names<Q>> Expect<Attestation<Q, A>> for K {
    fn __check(&self, held: &Attestation<Q, A>, path: &str, e: &mut Encoder) {
        if let Some(want) = self.__id(path, e) {
            if *held.question() != want {
                e.flag(WrongQuestion::about(path, *held.question(), want));
            }
        }
    }
    fn __ids(&self, path: &str, e: &mut Encoder, out: &mut Vec<QuestionId>) {
        out.extend(self.__id(path, e));
    }
}

impl<R: Rests, E: Expect<R>> Expect<&R> for E {
    fn __check(&self, held: &&R, path: &str, e: &mut Encoder) {
        <E as Expect<R>>::__check(self, *held, path, e)
    }
    fn __ids(&self, path: &str, e: &mut Encoder, out: &mut Vec<QuestionId>) {
        <E as Expect<R>>::__ids(self, path, e, out)
    }
}

// An absent answer is not a claim about anything.
impl<R: Rests, E: Expect<R>> Expect<Option<R>> for E {
    fn __check(&self, held: &Option<R>, path: &str, e: &mut Encoder) {
        if let Some(r) = held {
            <E as Expect<R>>::__check(self, r, path, e);
        }
    }
    fn __ids(&self, path: &str, e: &mut Encoder, out: &mut Vec<QuestionId>) {
        <E as Expect<R>>::__ids(self, path, e, out)
    }
}

impl<E> Sealed<tag::Expect> for Vec<E> {}
impl<R: Rests, E: Expect<R>> Expect<Vec<R>> for Vec<E> {
    fn __check(&self, held: &Vec<R>, path: &str, e: &mut Encoder) {
        if held.len() != self.len() {
            e.flag(WrongQuestion::count(path, held.len(), self.len()));
            return;
        }
        for (i, (h, want)) in held.iter().zip(self).enumerate() {
            <E as Expect<R>>::__check(want, h, &format!("{path}[{i}]"), e);
        }
    }
    fn __ids(&self, path: &str, e: &mut Encoder, out: &mut Vec<QuestionId>) {
        for (i, want) in self.iter().enumerate() {
            <E as Expect<R>>::__ids(want, &format!("{path}[{i}]"), e, out);
        }
    }
}

// The members of a set are not placed, so the relation is the set of questions: the answers held are about
// exactly the questions named, whichever answer is about which and however many say it.
impl<R: Rests, E: Expect<R>> Expect<AnswerSet<R>> for Vec<E> {
    fn __check(&self, held: &AnswerSet<R>, path: &str, e: &mut Encoder) {
        let mut want = Vec::new();
        <Vec<E> as Expect<Vec<R>>>::__ids(self, path, e, &mut want);
        want.sort();
        want.dedup();
        let mut links = Vec::new();
        held.__links(path, &mut links);
        let mut got: Vec<QuestionId> = links.iter().map(|l| *l.question()).collect();
        got.sort();
        got.dedup();
        if want != got {
            e.flag(WrongQuestion::members(path, got.len(), want.len()));
        }
    }
    fn __ids(&self, path: &str, e: &mut Encoder, out: &mut Vec<QuestionId>) {
        <Vec<E> as Expect<Vec<R>>>::__ids(self, path, e, out)
    }
}

/// A set of the answers a question rests on: which is which, and how many, does not matter (the
/// two sides of a symmetric comparison, a panel's votes, the scores of a test set). Hold it in a
/// field marked `#[question(upstream, about = ...)]`; everything in it is filed under the field's name. It holds
/// [`Attestation`](crate::Attestation)s (or references to them, where the function does not read them).
///
/// It is built *already in order and without repeats* (one answer by one role to one question,
/// saying one thing, is one member however often it is handed in), so the answers your function
/// reads are exactly the answers the basis records. A `Vec` of answers is the ordered form: a
/// different order is a changed basis.
///
/// ```
/// use attest::{crate_name, Answer, AnswerSet, Attestation, Attestor, Function, Question};
///
/// #[derive(Question, Clone)]
/// #[question(kind = "example.vote.v1", output = bool)]
/// struct Ballot(String);
///
/// #[derive(Question)]
/// #[question(kind = "example.tally.v1", output = u64)]
/// struct Tally { election: String, ballots: Vec<Ballot>, #[question(upstream, about = self.ballots.clone())] votes: AnswerSet<Attestation<Ballot, bool>> }
///
/// let voter: Attestor<Ballot, bool> = Attestor::service(crate_name!(), "voter", "1")?;
/// let yes = voter.record(&Ballot("a".into()), Answer::Given(true))?;
/// let no = voter.record(&Ballot("b".into()), Answer::Given(false))?;
/// let tally = Function::new(crate_name!(), "count-yes", "1", |t: &Tally| {
///     Answer::Given(t.votes.iter().filter(|v| v.given() == Some(&true)).count() as u64)
/// })?;
///
/// let once: AnswerSet<_> = [yes.clone(), no.clone()].into_iter().collect();
/// let twice: AnswerSet<_> = [no, yes.clone(), yes].into_iter().collect();
/// assert_eq!(once.len(), 2);
/// assert_eq!(twice.len(), 2, "the repeat is gone before the function can count it");
/// let ballots = || vec![Ballot("a".into()), Ballot("b".into())];
/// let (a, b) = (Tally { election: "e".into(), ballots: ballots(), votes: once }, Tally { election: "e".into(), ballots: ballots(), votes: twice });
/// assert_eq!(tally.ask(&a)?.given(), tally.ask(&b)?.given());
/// assert_eq!(tally.ask(&a)?.basis(), tally.ask(&b)?.basis());
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
pub struct AnswerSet<R: Rests> {
    items: Vec<R>,
}

impl<R: Rests> AnswerSet<R> {
    /// The members, in an order that depends only on what they are.
    pub fn iter(&self) -> core::slice::Iter<'_, R> {
        self.items.iter()
    }

    /// How many members.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }
}

impl<R: Rests> FromIterator<R> for AnswerSet<R> {
    fn from_iter<T: IntoIterator<Item = R>>(items: T) -> Self {
        // Two members with one set of links are one answer as far as the basis can tell; which of the
        // two is kept does not matter to a function, because a link covers everything it may read.
        let mut keyed: Vec<(Vec<Link>, R)> = items
            .into_iter()
            .map(|r| {
                let mut links = Vec::new();
                r.__links("", &mut links);
                (links, r)
            })
            .collect();
        keyed.sort_by(|a, b| a.0.cmp(&b.0));
        keyed.dedup_by(|later, kept| later.0 == kept.0);
        AnswerSet { items: keyed.into_iter().map(|(_, r)| r).collect() }
    }
}

impl<'a, R: Rests> IntoIterator for &'a AnswerSet<R> {
    type Item = &'a R;
    type IntoIter = core::slice::Iter<'a, R>;
    fn into_iter(self) -> Self::IntoIter {
        self.items.iter()
    }
}

impl<R: Rests + Clone> Clone for AnswerSet<R> {
    fn clone(&self) -> Self {
        AnswerSet { items: self.items.clone() }
    }
}

impl<R: Rests + fmt::Debug> fmt::Debug for AnswerSet<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_list().entries(&self.items).finish()
    }
}

impl<R: Rests> Sealed<tag::Rests> for AnswerSet<R> {}
impl<R: Rests> Rests for AnswerSet<R> {
    fn __links(&self, path: &str, out: &mut Vec<Link>) {
        for r in &self.items {
            r.__links(path, out);
        }
    }
}

/// Something read from outside, at a version the caller states: a table's revision, a rule
/// file's content hash, a day, how much history was read. The value travels with its version,
/// so it cannot be read without the version being on the record, and the value itself is part
/// of the record too: the version is the label people read, a digest of the value is what is
/// compared, so a different value under a reused version label is still a basis change.
///
/// Hold it in a question field marked `#[question(state)]`. It is not part of the question (the
/// question stays the same when the world moves) but it is part of what the answer rests on:
/// when the version or the value moves, a stored answer is `BasisChanged`, not wrong-lookup and
/// not a new attestor. A name or version that is blank, or has leading or trailing space or a
/// control character, is refused here, once, instead of at every use: a state with no version is
/// a dependency nobody can see move, and `"2 "` would be a second version for the first. If the
/// value is itself a question that rests on answers, those travel with it: the state rests on
/// what its value rests on.
///
/// ```
/// use attest::Versioned;
/// assert!(Versioned::new("rules", "2026-10", ()).is_ok());
/// assert!(Versioned::new("rules", " ", ()).is_err());
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Versioned<T> {
    name: &'static str,
    version: String,
    value: T,
    digest: [u8; 32],
    /// What the value's own encoding rests on (a value that is a question with an upstream
    /// field); empty for text, numbers and the like.
    basis: Basis,
    /// Set when the value is a question that holds an answer about the wrong thing. The state cannot be
    /// refused here (it is built before it is held), so it is refused where it is held: a question that
    /// rests on it is malformed too.
    wrong: Option<WrongQuestion>,
}

/// Preimage domain for the digest of a state's value. Frozen.
const STATE_DOMAIN: &str = "attest/state/1";

impl<T: Encode> Versioned<T> {
    /// `value` as read from the thing called `name` at `version`. Use `()` when only the
    /// version matters.
    pub fn new(name: &'static str, version: impl Into<String>, value: T) -> Result<Self, IdentityError> {
        let version = version.into();
        ident("state name", name)?;
        ident("state version", &version)?;
        let mut e = Encoder::new();
        e.str(STATE_DOMAIN);
        e.str(name);
        e.str(&version);
        value.__encode(&mut e);
        let basis = e.take_basis();
        let wrong = e.take_wrong();
        let digest = e.finish();
        Ok(Versioned { name, version, value, digest, basis, wrong })
    }
}

impl<T> Versioned<T> {
    /// What was read.
    pub fn value(&self) -> &T {
        &self.value
    }

    /// The state as a field of a question rests on it: itself, at `path`, and whatever its value
    /// rests on, under the same path.
    pub(crate) fn wrong(&self) -> Option<&WrongQuestion> {
        self.wrong.as_ref()
    }

    pub(crate) fn rests_at(&self, path: &str, into: &mut Basis) {
        into.push_state(StateRef { path: path.to_owned(), name: self.name.to_owned(), version: self.version.clone(), digest: self.digest });
        into.merge(self.basis.clone().under(path));
    }
}

/// One piece of outside state an answer rests on, as a stored row remembers it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct StateRef {
    path: String,
    name: String,
    version: String,
    digest: [u8; 32],
}

impl StateRef {
    /// Which field of the question held it.
    pub fn path(&self) -> &str {
        &self.path
    }
    /// What the state is called.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// The version the answer was made against.
    pub fn version(&self) -> &str {
        &self.version
    }
}

impl fmt::Display for StateRef {
    /// `rules: rules@2026-10 (value 8a114567)`; when only the value moved under a reused label,
    /// the label reads the same on both sides and the two digests tell them apart.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}@{} (value {})", short_path(&self.path), self.name, self.version, &HexOf(&self.digest).to_string()[..8])
    }
}

/// Everything an answer rests on besides the question and the attestor: the answers it was
/// made on top of and the outside state it read.
///
/// Written by the `Question` derive from the fields marked `upstream` and `state`; there is no
/// way to write one by hand. The question says what is being asked and stays the same when the
/// world moves; the basis says what the answer was built from and is compared on every
/// currency check. Every entry carries the path of the field that held it, so two fields of
/// one type that trade answers, a list that is reordered, or an `Option` that moves from one
/// slot to the other are a changed basis; the members of an [`AnswerSet`] share the field's
/// name, and an element of a `BTreeSet` of questions is addressed by its own content, so order
/// and repeats there do not matter.
///
/// Upstream answers are taken as [`Attestation`](crate::Attestation)s, never as stored rows, so an answer can only rest on one that was asked or checked
/// current:
///
/// ```compile_fail
/// #[derive(attest::Question)]
/// #[question(kind = "example.q.v1", output = A)]
/// struct Q { about: String, #[question(upstream, about = self.about.clone())] row: attest::Stored<u8> }
/// ```
///
/// An question nested in another brings its basis along; you do not repeat it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Basis {
    upstream: Vec<Link>,
    state: Vec<StateRef>,
}

impl Basis {
    pub(crate) fn push_link(&mut self, l: Link) {
        self.upstream.push(l);
    }

    pub(crate) fn push_state(&mut self, s: StateRef) {
        self.state.push(s);
    }

    pub(crate) fn merge(&mut self, other: Basis) {
        self.upstream.extend(other.upstream);
        self.state.extend(other.state);
    }

    /// Every entry's path moved one level down, under `seg`: a field name, `[i]`, or `{digest}`.
    pub(crate) fn under(mut self, seg: &str) -> Basis {
        let join = |path: &str| {
            if path.is_empty() {
                seg.to_owned()
            } else if path.starts_with('[') || path.starts_with('{') {
                format!("{seg}{path}")
            } else {
                format!("{seg}.{path}")
            }
        };
        for l in &mut self.upstream {
            l.path = join(&l.path);
        }
        for s in &mut self.state {
            s.path = join(&s.path);
        }
        self
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.upstream.is_empty() && self.state.is_empty()
    }

    pub(crate) fn normalised(mut self) -> Basis {
        self.upstream.sort();
        self.upstream.dedup();
        self.state.sort();
        self.state.dedup();
        self
    }

    /// What this basis has that `other` lacks. Both are sets of path-stamped entries, so this is exact.
    pub(crate) fn minus(&self, other: &Basis) -> Basis {
        Basis {
            upstream: self.upstream.iter().filter(|l| !other.upstream.contains(l)).cloned().collect(),
            state: self.state.iter().filter(|s| !other.state.contains(s)).cloned().collect(),
        }
    }

    /// The answers this one rests on, sorted and without repeats.
    pub fn upstreams(&self) -> &[Link] {
        &self.upstream
    }

    /// The outside state this one rests on, sorted and without repeats.
    pub fn states(&self) -> &[StateRef] {
        &self.state
    }

    /// Whether this basis includes every answer `r` stands for, exactly as it was, in whichever
    /// field it was held. Answers "which exact answer did this row rest on". An `r` that stands
    /// for no answer (a `None`, an empty `Vec`) is not rested on: `false`, so a missing answer is
    /// never reported as one that was used.
    pub fn rests_on<R: Rests>(&self, r: &R) -> bool {
        let mut links = Vec::new();
        r.__links("", &mut links);
        !links.is_empty() && links.iter().all(|l| self.upstream.iter().any(|held| held.same_answer(l)))
    }
}

impl fmt::Display for Basis {
    /// One line a log can carry: `answer left: function summarise (my_crate) on in1:ab12cd34 said an1:..; state rules: rules@2026-10 (value 8a114567)`.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_empty() {
            return f.write_str("nothing");
        }
        let mut first = true;
        for l in &self.upstream {
            if !first {
                f.write_str("; ")?;
            }
            first = false;
            write!(f, "answer {l}")?;
        }
        for s in &self.state {
            if !first {
                f.write_str("; ")?;
            }
            first = false;
            write!(f, "state {s}")?;
        }
        Ok(())
    }
}

struct HexOf<'a>(&'a [u8; 32]);
impl fmt::Display for HexOf<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write_hex(f, self.0)
    }
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct RoleWire {
    kind: String,
    crate_name: String,
    name: String,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct LinkWire {
    path: String,
    question: String,
    role: RoleWire,
    answer: String,
    /// Only on a link to a refusal: the digest of its words. Absent on a given answer, so rows
    /// that rest on given answers read and write exactly as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refusal: Option<String>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StateWire {
    path: String,
    name: String,
    version: String,
    value: String,
}

#[derive(Serialize, Deserialize, Default)]
#[serde(deny_unknown_fields)]
pub(crate) struct BasisWire {
    upstream: Vec<LinkWire>,
    state: Vec<StateWire>,
}

impl From<&Basis> for BasisWire {
    fn from(b: &Basis) -> Self {
        BasisWire {
            upstream: b
                .upstream
                .iter()
                .map(|u| LinkWire {
                    path: u.path.clone(),
                    question: u.question.to_string(),
                    role: RoleWire { kind: u.role.kind_text().to_owned(), crate_name: u.role.crate_name_text().to_owned(), name: u.role.name().to_owned() },
                    answer: u.answer.to_string(),
                    refusal: u.refusal.as_ref().map(|r| format!("rd1:{}", HexOf(r))),
                })
                .collect(),
            state: b
                .state
                .iter()
                .map(|s| StateWire { path: s.path.clone(), name: s.name.clone(), version: s.version.clone(), value: format!("sv1:{}", HexOf(&s.digest)) })
                .collect(),
        }
    }
}

impl BasisWire {
    pub(crate) fn parse(self) -> Result<Basis, &'static str> {
        let mut b = Basis::default();
        for u in self.upstream {
            if u.path.trim().is_empty() {
                return Err("basis answer with a blank path");
            }
            b.upstream.push(Link {
                path: u.path,
                question: QuestionId::parse(&u.question)?,
                role: Role::from_wire(&u.role.kind, &u.role.crate_name, &u.role.name)?,
                answer: AnswerDigest::parse(&u.answer)?,
                refusal: match u.refusal {
                    Some(r) => Some(decode_hex(r.strip_prefix("rd1:").ok_or("basis answer: unsupported refusal digest prefix")?)?),
                    None => None,
                },
            });
        }
        for s in self.state {
            if s.path.trim().is_empty() || s.name.trim().is_empty() || s.version.trim().is_empty() {
                return Err("basis state with a blank path, name or version");
            }
            let digest = decode_hex(s.value.strip_prefix("sv1:").ok_or("basis state: unsupported value digest prefix")?)?;
            b.state.push(StateRef { path: s.path, name: s.name, version: s.version, digest });
        }
        Ok(b.normalised())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, reason = "unit tests assert by panicking")]
    use super::*;
    use crate::Answer;

    fn digest<A: Serialize>(a: Answer<A>) -> String {
        AnswerDigest::of(&a).unwrap().to_string()
    }

    #[test]
    fn golden_answer_digests_are_frozen() {
        // Cross-checked against evidence/golden_layout.py, which does not import the crate.
        assert_eq!(digest(Answer::Given(5u64)), "an1:23326170b730c6be74bfc4c47efa5108e2f32f054818e1bb962deb8f31c2833e");
        assert_eq!(digest(Answer::Given(5i8)), digest(Answer::Given(5u128)));
        assert_eq!(digest(Answer::Given(-0.0f64)), "an1:3cdfaf8a0842897ee3ee4543eaf636f809f6b3bd5dd1cbf04f3e31dd1623cea7");
        assert_eq!(digest(Answer::Given(0.0f64)), digest(Answer::Given(-0.0f64)));
        let refused = |why: &str| Answer::<u8>::Declined { detail: why.into() };
        assert_eq!(digest(refused("no")), "an1:abce14dbf0db67f948b5c60464b2ebab1183a61dac3752c07302dfcb231a2681");
        assert_eq!(digest(refused("no")), digest(refused("a different sentence")));
    }

    #[test]
    fn a_path_for_a_log_line_cuts_a_set_elements_digest_and_survives_any_text() {
        let digest = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        assert_eq!(short_path(&format!("claims{{{digest}}}.evidence")), "claims{01234567}.evidence");
        assert_eq!(short_path("before"), "before");
        // a stored row is a claim: whatever text its path holds must print without panicking
        for hostile in ["{", "}", "{}", "a{", "{b", "{{}}", "}{", "x{\u{e9}\u{e9}\u{e9}\u{e9}\u{e9}}y", "[0]{\u{1F600}}", ""] {
            let _ = short_path(hostile);
        }
    }

    #[test]
    fn a_digest_can_be_part_of_a_question() {
        #[derive(crate::Question)]
        #[question(kind = "t.about-one-answer.v1", output = ())]
        struct AboutOne {
            answer: AnswerDigest,
        }
        let (a, b) = (AnswerDigest::of(&Answer::Given(1u8)).unwrap(), AnswerDigest::of(&Answer::Given(2u8)).unwrap());
        assert_ne!(QuestionId::from_question(&AboutOne { answer: a }), QuestionId::from_question(&AboutOne { answer: b }));
    }
}
