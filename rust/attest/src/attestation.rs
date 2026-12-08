use crate::__private::{tag, Sealed};
use crate::answer::Answer;
use crate::attestor::Reader;
use crate::basis::{AnswerDigest, Basis, BasisWire, Link, Rests};
use crate::canon::Unrecordable;
use crate::encoding::{prepare, Question, QuestionId};
use crate::identity::{AttestorId, Identity, Role};
use core::fmt;
use core::marker::PhantomData;
use serde::de::{self, DeserializeOwned, Error as _, IgnoredAny, MapAccess, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

fn clip(text: &str) -> String {
    match text.char_indices().nth(80) {
        Some((i, _)) => format!("{}...", &text[..i]),
        None => text.to_owned(),
    }
}

/// The wire format tag. A reader accepts every tag ever written; a writer emits only the
/// newest. History starts here: nothing was ever stored under an earlier tag. The tag is
/// spelled once, here, and read and written through this type, so no code compares a string to it.
#[derive(Serialize, Deserialize)]
enum Format {
    #[serde(rename = "attest/1")]
    V1,
}

/// What a reader finds under `format`: a tag it knows, or one it does not (a newer writer's).
#[derive(Deserialize)]
#[serde(untagged)]
enum FormatRead {
    Known(Format),
    Newer(String),
}

/// The keys of a stored row, as serde reads them: a typed key, so the reader matches variants and not strings.
#[derive(Deserialize)]
#[serde(field_identifier, rename_all = "snake_case")]
enum Key {
    Format,
    Question,
    Attestor,
    Basis,
    AnswerDigest,
    Answer,
    Other(String),
}

/// An answer to one question, by one attestor, and proven so: the only way to hold one is to
/// have asked or recorded through an [`Attestor`](crate::Attestor) (or to have re-validated a
/// [`Stored`] against a [`Reader`]).
///
/// It has no public constructor, no public fields, and no `Deserialize`:
///
/// ```compile_fail
/// # #[derive(attest::Question)] #[question(kind = "q", output = u8)] struct Q;
/// let _: attest::Attestation<Q, u8> = serde_json::from_str("{}").unwrap();
/// ```
///
/// ```compile_fail
/// # use attest::{Answer, Attestation};
/// let _ = Attestation { answer: Answer::Given(1u8) };
/// ```
pub struct Attestation<Q: Question, A> {
    question: QuestionId,
    attestor: AttestorId,
    role: Role,
    basis: Basis,
    answer: Answer<A>,
    digest: AnswerDigest,
    _of: PhantomData<fn(&Q)>,
}

impl<Q: Question, A> Attestation<Q, A> {
    /// The one door an answer goes through on its way to becoming an attestation. It refuses an
    /// answer that would be written and then could not be opened as the same value, because the
    /// attestor was paid for and the row would be poison: a NaN, an answer type JSON cannot write
    /// (a map with tuple keys), `Some(None)` (JSON has one `null` for both), an untagged enum whose
    /// variants read back as one another, a `HashSet` whose order differs after reading.
    ///
    /// The check is the round trip through JSON, the one format every serde user can write. A
    /// type that fails it is refused whatever format the row is kept in, so a row is the same
    /// everywhere. A `#[serde(skip)]` field comes back as its default, so the read-back differs and the
    /// write is refused, as long as the type's `PartialEq` compares that field (the derived one does);
    /// a hand-written `PartialEq` that ignores it is the one thing this cannot see.
    pub(crate) fn mint(question: QuestionId, identity: &Identity, attestor: AttestorId, basis: Basis, answer: Answer<A>) -> Result<Self, Unrecordable>
    where
        A: Serialize + DeserializeOwned + PartialEq,
    {
        let digest = AnswerDigest::of(&answer)?;
        let text = serde_json::to_string(&answer).map_err(|e| Unrecordable(format!("the answer cannot be written as JSON: {e}")))?;
        let back: Answer<A> =
            serde_json::from_str(&text).map_err(|e| Unrecordable(format!("the answer is written but cannot be read back: {e} (written as {})", clip(&text))))?;
        if back != answer {
            return Err(Unrecordable(format!(
                "the answer does not read back as the same value (an untagged enum, `Some(None)`, a `#[serde(skip)]` field): written as {}",
                clip(&text)
            )));
        }
        if AnswerDigest::of(&back)? != digest {
            return Err(Unrecordable(
                "the answer reads back with a different digest (a HashSet's order differs after reading: use a Vec or a BTreeSet)".into(),
            ));
        }
        Ok(Attestation { question, attestor, role: identity.role(), basis, answer, digest, _of: PhantomData })
    }

    pub(crate) fn link(&self) -> Link {
        Link::new(self.question, self.role.clone(), self.digest, &self.answer)
    }

    /// What this answer was made on top of.
    pub fn basis(&self) -> &Basis {
        &self.basis
    }

    /// Which question this answers.
    pub fn question(&self) -> &QuestionId {
        &self.question
    }

    /// Which attestor gave it. For keys and logs. A function that reads this (or `basis()`)
    /// makes its answer depend on something the basis of whatever rests on it does not compare
    /// (the version is deliberately not compared), so the row stays current after the thing it
    /// read has moved: a function reads `given()`, and the words of a refusal.
    pub fn attestor(&self) -> &AttestorId {
        &self.attestor
    }

    /// What the answer said, digested: equal for equal answers, whoever gave them.
    pub fn answer_digest(&self) -> &AnswerDigest {
        &self.digest
    }

    /// The answer.
    pub fn answer(&self) -> &Answer<A> {
        &self.answer
    }

    /// The value, if the attestor answered. `None` is not a default: it means the attestor
    /// did not answer, which you should handle, not fill in.
    pub fn given(&self) -> Option<&A> {
        match &self.answer {
            Answer::Given(a) => Some(a),
            Answer::Declined { .. } => None,
        }
    }
}

impl<Q: Question, A: Clone> Clone for Attestation<Q, A> {
    fn clone(&self) -> Self {
        Attestation {
            question: self.question,
            attestor: self.attestor,
            role: self.role.clone(),
            basis: self.basis.clone(),
            answer: self.answer.clone(),
            digest: self.digest,
            _of: PhantomData,
        }
    }
}

impl<Q: Question, A: fmt::Debug> fmt::Debug for Attestation<Q, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Attestation")
            .field("question", &self.question)
            .field("attestor", &self.attestor)
            .field("basis", &self.basis)
            .field("answer", &self.answer)
            .finish()
    }
}

impl<Q: Question, A: PartialEq> PartialEq for Attestation<Q, A> {
    fn eq(&self, o: &Self) -> bool {
        self.question == o.question && self.attestor == o.attestor && self.basis == o.basis && self.answer == o.answer
    }
}

impl<Q: Question, A> Sealed<tag::Rests> for Attestation<Q, A> {}
impl<Q: Question, A> Rests for Attestation<Q, A> {
    fn __links(&self, path: &str, out: &mut Vec<Link>) {
        out.push(self.link().at(path));
    }
}

/// A question that holds an answer about something other than what the question says that answer is
/// about (its `about`), so it has no id and cannot be asked, recorded or looked up. Says which field and
/// what the two were.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WrongQuestion {
    path: String,
    why: Why,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Why {
    About { held: QuestionId, asked: QuestionId },
    Count { held: usize, asked: usize },
    Members { held: usize, asked: usize },
}

impl WrongQuestion {
    pub(crate) fn about(path: &str, held: QuestionId, asked: QuestionId) -> Self {
        WrongQuestion { path: path.to_owned(), why: Why::About { held, asked } }
    }
    pub(crate) fn count(path: &str, held: usize, asked: usize) -> Self {
        WrongQuestion { path: path.to_owned(), why: Why::Count { held, asked } }
    }
    pub(crate) fn members(path: &str, held: usize, asked: usize) -> Self {
        WrongQuestion { path: path.to_owned(), why: Why::Members { held, asked } }
    }

    /// The same result one level down, under `seg`: how a basis path nests.
    pub(crate) fn under(mut self, seg: &str) -> Self {
        self.path = if self.path.is_empty() {
            seg.to_owned()
        } else if self.path.starts_with('[') || self.path.starts_with('{') {
            format!("{seg}{}", self.path)
        } else {
            format!("{seg}.{}", self.path)
        };
        self
    }
}

impl fmt::Display for WrongQuestion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let path = &self.path;
        match &self.why {
            Why::About { held, asked } => write!(f, "the answer held in `{path}` is about {held}, but this question says it is about {asked}"),
            Why::Count { held, asked } => write!(f, "`{path}` holds {held} answers, but this question names {asked} questions to hold answers about"),
            Why::Members { held, asked } => write!(
                f,
                "the answers held in `{path}` are about {held} questions, which are not the {asked} this question names"
            ),
        }
    }
}

impl std::error::Error for WrongQuestion {}

#[derive(Serialize)]
struct WireOut<'a, A> {
    format: Format,
    question: String,
    attestor: String,
    basis: BasisWire,
    answer_digest: String,
    answer: &'a Answer<A>,
}

fn wire_out<'a, A>(
    question: &QuestionId,
    attestor: &AttestorId,
    basis: &Basis,
    digest: &AnswerDigest,
    answer: &'a Answer<A>,
) -> WireOut<'a, A> {
    WireOut {
        format: Format::V1,
        question: question.to_string(),
        attestor: attestor.to_string(),
        basis: BasisWire::from(basis),
        answer_digest: digest.to_string(),
        answer,
    }
}

impl<Q: Question, A: Serialize> Serialize for Attestation<Q, A> {
    /// Always writes the newest format. Needs a self-describing format (JSON, CBOR,
    /// MessagePack with names...) on the way back in.
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        wire_out(&self.question, &self.attestor, &self.basis, &self.digest, &self.answer).serialize(s)
    }
}

/// An attestation read back from storage. Its provenance is a claim made by whatever you
/// stored, not a fact, so its answer is deliberately hard to reach: promote it with
/// [`into_current`](Stored::into_current), which checks it against a live [`Reader`] and the
/// actual question, or look at it through [`unverified`](Stored::unverified).
///
/// It serializes back to the same wire form, so copying or exporting rows does not need the
/// original text.
///
/// ```compile_fail
/// // A stored record cannot be used as if it were a checked attestation.
/// # use attest::*;
/// # #[derive(Question)] #[question(kind = "q", output = u8)] struct Q;
/// fn takes(_: Attestation<Q, u8>) {}
/// fn f(s: Stored<u8>) { takes(s) }
/// ```
///
/// ```compile_fail
/// // The answer type of the record must be the answer type of the attestor.
/// use attest::*;
/// # #[derive(Question)] #[question(kind = "q", output = String)] struct Q;
/// fn f(s: Stored<u8>, d: &Reader<Q, String>) { let _ = s.into_current(d, &Q); }
/// ```
///
/// ```compile_fail
/// // And has no `answer()` that skips the check.
/// fn f(s: attest::Stored<u8>) { let _ = s.answer(); }
/// ```
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Stored<A> {
    question: QuestionId,
    attestor: AttestorId,
    basis: Basis,
    answer: Answer<A>,
    digest: AnswerDigest,
}

impl<A: Serialize> Serialize for Stored<A> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        wire_out(&self.question, &self.attestor, &self.basis, &self.digest, &self.answer).serialize(s)
    }
}

impl<'de, A: DeserializeOwned + Serialize> Deserialize<'de> for Stored<A> {
    /// An unknown (newer) format is an error, never a silent "stale": the caller must know
    /// the data is unreadable here rather than quietly re-ask everything. So is a row whose
    /// answer no longer matches the digest written beside it: the row was edited, or the
    /// answer type's serialized shape changed without the attestor's version changing.
    ///
    /// Fields are read in any order (a database JSON column may reorder keys) and without buffering, so
    /// answer types that serde cannot buffer (128-bit integers, integer map keys) read back
    /// like any other.
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        d.deserialize_map(StoredVisitor(PhantomData))
    }
}

struct StoredVisitor<A>(PhantomData<A>);

impl<'de, A: DeserializeOwned + Serialize> Visitor<'de> for StoredVisitor<A> {
    type Value = Stored<A>;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a stored attestation")
    }

    fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<Stored<A>, M::Error> {
        fn once<T, E: de::Error>(slot: &mut Option<T>, v: T, name: &'static str) -> Result<(), E> {
            if slot.replace(v).is_some() {
                return Err(E::duplicate_field(name));
            }
            Ok(())
        }
        let mut format: Option<FormatRead> = None;
        let mut question: Option<String> = None;
        let mut attestor: Option<String> = None;
        let mut basis: Option<BasisWire> = None;
        let mut digest: Option<String> = None;
        let mut answer: Option<Answer<A>> = None;
        let mut unknown: Option<String> = None;

        while let Some(key) = map.next_key::<Key>()? {
            // Once a newer format is known, nothing else is this reader's business: ignore the
            // body and say so below.
            let newer = matches!(format, Some(FormatRead::Newer(_)));
            if newer {
                map.next_value::<IgnoredAny>()?;
                continue;
            }
            match key {
                Key::Format => once(&mut format, map.next_value()?, "format")?,
                Key::Question => once(&mut question, map.next_value()?, "question")?,
                Key::Attestor => once(&mut attestor, map.next_value()?, "attestor")?,
                Key::Basis => once(&mut basis, map.next_value()?, "basis")?,
                Key::AnswerDigest => once(&mut digest, map.next_value()?, "answer_digest")?,
                Key::Answer => once(&mut answer, map.next_value()?, "answer")?,
                Key::Other(name) => {
                    map.next_value::<IgnoredAny>()?;
                    unknown.get_or_insert(name);
                }
            }
        }

        match format.ok_or_else(|| M::Error::missing_field("format"))? {
            FormatRead::Known(Format::V1) => {}
            FormatRead::Newer(tag) => return Err(M::Error::custom(format!("stored attestation was written in a format this library does not understand (`{tag}`)"))),
        }
        if let Some(field) = unknown {
            return Err(M::Error::unknown_field(&field, &["format", "question", "attestor", "basis", "answer_digest", "answer"]));
        }
        let basis = basis.ok_or_else(|| M::Error::missing_field("basis"))?.parse().map_err(M::Error::custom)?;
        let claimed = AnswerDigest::parse(&digest.ok_or_else(|| M::Error::missing_field("answer_digest"))?).map_err(M::Error::custom)?;
        let answer = answer.ok_or_else(|| M::Error::missing_field("answer"))?;
        let actual = AnswerDigest::of(&answer).map_err(M::Error::custom)?;
        if claimed != actual {
            return Err(M::Error::custom(
                "stored answer does not match its digest: the row was edited, the answer type's shape changed without a new attestor version, or the answer type does not serialize in a fixed order (a HashSet: use a Vec or a BTreeSet)",
            ));
        }
        Ok(Stored {
            question: QuestionId::parse(&question.ok_or_else(|| M::Error::missing_field("question"))?).map_err(M::Error::custom)?,
            attestor: AttestorId::parse(&attestor.ok_or_else(|| M::Error::missing_field("attestor"))?).map_err(M::Error::custom)?,
            basis,
            answer,
            digest: actual,
        })
    }
}

impl<A> Stored<A> {
    /// Which attestor this claims gave it. A claim read from your database: good for display
    /// and for looking up a registry row, not for deciding whom to believe until
    /// [`into_current`](Stored::into_current) has passed.
    pub fn attestor(&self) -> &AttestorId {
        &self.attestor
    }

    /// What this claims to have been made on top of.
    pub fn basis(&self) -> &Basis {
        &self.basis
    }

    /// The stored answer with no check at all. Fine for display or for showing something while
    /// a refresh runs; never for acting on.
    pub fn unverified(&self) -> &Answer<A> {
        &self.answer
    }

    /// Promote to an [`Attestation`] if, and only if, `who` is the attestor that gave this
    /// and `question` is the question it was about and what it rests on is what `question` rests on
    /// now. Otherwise hand the record back inside the [`Rejection`] saying which check failed,
    /// and for the last one, what moved.
    ///
    /// "Current" means exactly this: same question id, same attestor id, same [`Basis`] (the
    /// answers and outside state it rests on, answers included). It is equality of
    /// derivations, not a judgement about whether a difference would have mattered. The one
    /// spot where equality looks past an attestor id is an answer it rests on: that is compared by
    /// the role that gave it and what it said (see [`Link`]), so a new version of an upstream
    /// attestor that says the same thing leaves everything below it current.
    pub fn into_current<Q: Question>(self, who: &Reader<Q, A>, question: &Q) -> Result<Attestation<Q, A>, Rejection<A>> {
        // A question that holds an answer about the wrong thing has no id, so no row can be about it.
        let Ok((question_id, basis)) = prepare(question) else {
            return Err(Rejection::DifferentQuestion(Box::new(self)));
        };
        if self.question != question_id {
            return Err(Rejection::DifferentQuestion(Box::new(self)));
        }
        if self.attestor != *who.id() {
            return Err(Rejection::AttestorChanged(Box::new(self)));
        }
        if self.basis != basis {
            let (lost, gained) = (self.basis.minus(&basis), basis.minus(&self.basis));
            return Err(Rejection::BasisChanged { stored: Box::new(self), lost, gained });
        }
        Ok(Attestation {
            question: self.question,
            attestor: self.attestor,
            role: who.identity().role(),
            basis: self.basis,
            answer: self.answer,
            digest: self.digest,
            _of: PhantomData,
        })
    }
}

/// A stored record that is not current, and why. A `Rejection` means "re-ask", not "abort": it
/// is deliberately not a `std::error::Error`, so `?` cannot turn the first stale row of a
/// refresh loop into the end of the loop. The row is boxed so the `Err` side of
/// [`Stored::into_current`] stays small (clippy `result_large_err`); the box derefs to the row.
#[must_use]
pub enum Rejection<A> {
    /// Given by a different attestor than today's: a prompt, model, code version, API version
    /// or labeller has changed since. Reached through a `(question, role)` index (a lookup by
    /// `(question, attestor)` misses after a bump instead), where it hands back the previous answer.
    AttestorChanged(Box<Stored<A>>),
    /// About a different question than the one asked about (or the question asked has no id because it
    /// holds an answer about the wrong thing: `QuestionId::from_question` says which). Found by `(question, attestor)` it
    /// means the key and the row disagree: a bug in the caller. Found by your own record id it is
    /// what an edited record looks like: re-ask.
    DifferentQuestion(Box<Stored<A>>),
    /// Same question, same attestor, but something it rests on has moved: an upstream answer
    /// was re-made (said other words, or came from another role), it now sits in another field
    /// of the question, or outside state changed version. (A withdrawal reaches it only when the
    /// question holds the withdrawal as an upstream field of its own.) `lost` is what the stored
    /// row rested on that the question no longer does; `gained` is what the question rests on
    /// now that the row did not. A dependency that moved shows up once in each, with the field
    /// that held it.
    BasisChanged {
        /// The row, still readable (to show while the refresh runs).
        stored: Box<Stored<A>>,
        /// What it rested on that is gone.
        lost: Basis,
        /// What the question rests on now that it did not.
        gained: Basis,
    },
}

impl<A> Rejection<A> {
    /// The row that failed the check, whichever check it was.
    pub fn stored(&self) -> &Stored<A> {
        match self {
            Rejection::AttestorChanged(s) | Rejection::DifferentQuestion(s) => s,
            Rejection::BasisChanged { stored, .. } => stored,
        }
    }
}

impl<A> fmt::Display for Rejection<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rejection::AttestorChanged(s) => write!(
                f,
                "stored answer was given by {}, which is not today's attestor (its prompt, model, version or guidelines moved)",
                s.attestor
            ),
            Rejection::DifferentQuestion(s) => write!(
                f,
                "stored answer is about {}, not the question asked (a wrong lookup key, the thing was edited, or the question asked holds an answer about the wrong thing: `QuestionId::from_question` says)",
                s.question
            ),
            Rejection::BasisChanged { lost, gained, .. } => {
                write!(f, "what the answer rests on moved: it rested on [{lost}] that it no longer does, and now rests on [{gained}]")
            }
        }
    }
}

impl<A> fmt::Debug for Rejection<A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Rejection::AttestorChanged(s) => f.debug_tuple("AttestorChanged").field(&s.attestor).finish(),
            Rejection::DifferentQuestion(s) => f.debug_tuple("DifferentQuestion").field(&s.question).finish(),
            Rejection::BasisChanged { lost, gained, .. } => f.debug_struct("BasisChanged").field("lost", lost).field("gained", gained).finish(),
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing, reason = "unit tests assert by panicking")]
    use super::*;
    use crate::{crate_name, AnswerSet, Attestor, Encode, Function, Question, Versioned};

    #[derive(Question, Clone)]
    #[question(kind = "t.word.v1", output = u64)]
    struct Word(String);

    // A question names its answer type, so the tests that answer one word in other types need a question for each.
    type Big = (u128, std::collections::BTreeMap<u64, f64>);
    #[derive(Question, Clone)]
    #[question(kind = "t.big-word.v1", output = Big)]
    struct BigWord(String);
    #[derive(Question, Clone)]
    #[question(kind = "t.float-word.v1", output = f64)]
    struct FloatWord(String);
    #[derive(Question, Clone)]
    #[question(kind = "t.narrow-word.v1", output = u32)]
    struct NarrowWord(String);
    #[derive(Question, Clone)]
    #[question(kind = "t.maybe-word.v1", output = Option<u64>)]
    struct MaybeWord(String);

    fn len_v1(w: &Word) -> Answer<u64> {
        if w.0.is_empty() {
            return Answer::Declined { detail: "empty".into() };
        }
        Answer::Given(w.0.len() as u64)
    }

    fn len(v: &str) -> Function<Word, u64> {
        Function::new(crate_name!(), "len", v, len_v1).unwrap()
    }
    fn human(guidelines: &str) -> Attestor<Word, u64> {
        Attestor::human(crate_name!(), "person:1", guidelines).unwrap()
    }
    fn word(s: &str) -> Word {
        Word(s.into())
    }
    /// Two answers to the one question `word("w")` that say different things: a re-draw. Tests that move an
    /// answer between fields or reorder a list need answers about the same question, since a question names
    /// what each of its answers is about.
    fn drew(n: u64) -> Attestation<Word, u64> {
        let draw: Attestor<Word, u64> = Attestor::service(crate_name!(), "draw", "1").unwrap();
        draw.record(&word("w"), Answer::Given(n)).unwrap()
    }
    fn round_trip<Q: Question, A: Serialize + DeserializeOwned>(a: &Attestation<Q, A>) -> Stored<A> {
        serde_json::from_str(&serde_json::to_string(a).unwrap()).unwrap()
    }

    #[test]
    fn round_trip_then_current_then_changed_then_different_question() {
        let (v1, v2) = (len("1"), len("2"));
        let json = serde_json::to_string(&v1.ask(&word("abc")).unwrap()).unwrap();

        let stored: Stored<u64> = serde_json::from_str(&json).unwrap();
        let d = stored.clone().into_current(&v1, &word("abc")).unwrap();
        assert_eq!(d.answer(), &Answer::Given(3));

        assert!(matches!(stored.clone().into_current(&v2, &word("abc")), Err(Rejection::AttestorChanged(_))));
        assert!(matches!(stored.into_current(&v1, &word("abd")), Err(Rejection::DifferentQuestion(_))));
    }

    #[test]
    fn not_given_is_stored_and_current_like_any_answer() {
        let v1 = len("1");
        let json = serde_json::to_string(&v1.ask(&word("")).unwrap()).unwrap();
        assert!(json.contains(r#""declined":{"detail":"empty"}"#), "{json}");
        let stored: Stored<u64> = serde_json::from_str(&json).unwrap();
        assert!(stored.into_current(&v1, &word("")).is_ok());
    }

    #[test]
    fn key_order_does_not_matter() {
        // a database JSON column may reorder keys; the tag must not need to come first.
        let v1 = len("1");
        let j = serde_json::to_value(v1.ask(&word("abc")).unwrap()).unwrap();
        let reordered: String = {
            let mut keys: Vec<_> = j.as_object().unwrap().keys().cloned().collect();
            keys.reverse();
            let parts: Vec<String> = keys.iter().map(|k| format!("{:?}:{}", k, j[k])).collect();
            format!("{{{}}}", parts.join(","))
        };
        assert!(!reordered.starts_with(r#"{"format""#), "{reordered}");
        let stored: Stored<u64> = serde_json::from_str(&reordered).unwrap();
        assert!(stored.into_current(&v1, &word("abc")).is_ok());
    }

    #[test]
    fn newer_format_and_unknown_fields_are_loud() {
        let newer = r#"{"format":"attest/99","anything":1}"#;
        let e = serde_json::from_str::<Stored<u64>>(newer).unwrap_err().to_string();
        assert!(e.contains("does not understand"), "{e}");

        let mut j = serde_json::to_value(len("1").ask(&word("abc")).unwrap()).unwrap();
        j["extra"] = true.into();
        assert!(serde_json::from_value::<Stored<u64>>(j).is_err());
    }

    #[test]
    fn an_edited_answer_is_refused_at_read() {
        let mut j = serde_json::to_value(len("1").ask(&word("abc")).unwrap()).unwrap();
        j["answer"] = serde_json::json!({"given": 999});
        let e = serde_json::from_value::<Stored<u64>>(j).unwrap_err().to_string();
        assert!(e.contains("does not match its digest"), "{e}");
    }

    #[test]
    fn answers_serde_cannot_buffer_read_back() {
        // 128-bit integers and integer map keys broke the old tagged-enum reader.
        let big: Attestor<BigWord, Big> = Attestor::service(crate_name!(), "big", "1").unwrap();
        let ans: Big = (u128::MAX, std::collections::BTreeMap::from([(7u64, 1.5f64)]));
        let d = big.record(&BigWord("x".into()), Answer::Given(ans.clone())).unwrap();
        let back: Stored<Big> = round_trip(&d);
        assert_eq!(back.into_current(&big, &BigWord("x".into())).unwrap().given(), Some(&ans));
    }

    #[test]
    fn an_answer_that_cannot_be_stored_is_refused_at_the_door() {
        let fl: Attestor<FloatWord, f64> = Attestor::service(crate_name!(), "fl", "1").unwrap();
        assert!(fl.record(&FloatWord("x".into()), Answer::Given(f64::NAN)).is_err());
        assert!(fl.record(&FloatWord("x".into()), Answer::Given(1.5)).is_ok());
    }

    #[test]
    fn negative_zero_survives_a_database_that_prints_it_as_zero() {
        // A `jsonb` column hands -0.0 back as 0.0. The digest written beside the row must not care.
        let fl: Attestor<FloatWord, f64> = Attestor::service(crate_name!(), "fl", "1").unwrap();
        let made = fl.record(&FloatWord("x".into()), Answer::Given(-0.0)).unwrap();
        let mut j = serde_json::to_value(&made).unwrap();
        j["answer"] = serde_json::json!({"given": 0.0});
        let stored: Stored<f64> = serde_json::from_value(j).expect("a digest that survives jsonb");
        assert!(stored.into_current(&fl, &FloatWord("x".into())).is_ok());
    }

    #[test]
    fn a_wider_integer_type_reads_the_same_row() {
        // Same value, same row, whether the answer type says u32 or u128: the type is not the number.
        let a: Attestor<NarrowWord, u32> = Attestor::service(crate_name!(), "n", "1").unwrap();
        let made = a.record(&NarrowWord("x".into()), Answer::Given(5)).unwrap();
        let json = serde_json::to_string(&made).unwrap();
        let wide: Stored<u128> = serde_json::from_str(&json).expect("same digest under a wider type");
        assert_eq!(wide.unverified(), &Answer::Given(5u128));
        let signed: Stored<i64> = serde_json::from_str(&json).expect("and under a signed one");
        assert_eq!(signed.unverified(), &Answer::Given(5i64));
    }

    #[test]
    fn two_refusals_are_one_draw_but_what_rests_on_them_rests_on_their_words() {
        let m: Attestor<Word, u64> = Attestor::service(crate_name!(), "m", "1").unwrap();
        let refused = |why: &str| Answer::Declined { detail: why.into() };
        let a = m.record(&word("x"), refused("I cannot help with that")).unwrap();
        let b = m.record(&word("x"), refused("Sorry, no.")).unwrap();
        assert_eq!(a.answer_digest(), b.answer_digest(), "one draw: the digest leaves the words out");
        assert_ne!(a.answer(), b.answer(), "the text is kept");
        let c = m.record(&word("x"), Answer::Given(0)).unwrap();
        assert_ne!(a.answer_digest(), c.answer_digest(), "not giving an answer is not giving zero");

        // The gauntlet's ticket router: a function that reads the words of a refusal.
        #[derive(Question)]
        #[question(kind = "t.route.v1", output = String)]
        struct Route {
            ticket: String,
            #[question(upstream, about = Word("x".into()))]
            said: Attestation<Word, u64>,
        }
        fn route(r: &Route) -> Answer<String> {
            match r.said.answer() {
                Answer::Declined { detail } if detail.contains("spam") => Answer::Given("close as spam".into()),
                _ => Answer::Given("escalate to a human".into()),
            }
        }
        let router = Function::new(crate_name!(), "route", "1", route).unwrap();
        let (spam, other) = (m.record(&word("x"), refused("looks like spam")).unwrap(), m.record(&word("x"), refused("customer is angry")).unwrap());
        assert_eq!(spam.answer_digest(), other.answer_digest());
        let ask = |t: &Attestation<Word, u64>| Route { ticket: "t".into(), said: t.clone() };
        let stored = round_trip(&router.ask(&ask(&spam)).unwrap());
        assert_eq!(stored.unverified(), &Answer::Given("close as spam".to_string()));
        let Err(Rejection::BasisChanged { lost, gained, .. }) = stored.clone().into_current(&router, &ask(&other)) else {
            panic!("the row was served as current for words it was not computed from")
        };
        assert_eq!((lost.upstreams().len(), gained.upstreams().len()), (1, 1));
        assert!(gained.to_string().contains("in words"), "{gained}");
        assert!(stored.into_current(&router, &ask(&spam)).is_ok());

        // A given answer has no words, so a new version that says the same thing still changes nothing below it.
        let (g1, g2) = (m.record(&word("x"), Answer::Given(1)).unwrap(), Attestor::<Word, u64>::service(crate_name!(), "m", "2").unwrap().record(&word("x"), Answer::Given(1)).unwrap());
        assert_eq!(prepare(&ask(&g1)).unwrap().1, prepare(&ask(&g2)).unwrap().1);
    }

    #[test]
    fn a_refusals_words_survive_the_wire_and_old_rows_without_them_read() {
        let m: Attestor<Word, u64> = Attestor::service(crate_name!(), "m", "1").unwrap();
        let refused = m.record(&word("x"), Answer::Declined { detail: "no".into() }).unwrap();
        #[derive(Question)]
        #[question(kind = "t.after-refusal.v1", output = bool)]
        struct After {
            w: String,
            #[question(upstream, about = Word(self.w.clone()))]
            up: Attestation<Word, u64>,
        }
        let after: Attestor<After, bool> = Attestor::service(crate_name!(), "after", "1").unwrap();
        let q = After { w: "x".into(), up: refused.clone() };
        let text = serde_json::to_string(&after.record(&q, Answer::Given(true)).unwrap()).unwrap();
        assert!(text.contains(r#""refusal":"rd1:"#), "{text}");
        let back: Stored<bool> = serde_json::from_str(&text).unwrap();
        assert!(back.into_current(&after, &q).is_ok());
        // a row written before links to a refusal carried its words: it reads, and is re-asked (never served)
        let old = text.replacen(&text[text.find(r#","refusal":"#).unwrap()..text.find(r#""}],"state""#).unwrap() + 1], "", 1);
        let old: Stored<bool> = serde_json::from_str(&old).unwrap();
        assert!(matches!(old.into_current(&after, &q), Err(Rejection::BasisChanged { .. })));
        // a link to a given answer is written exactly as before: no new key
        let given = m.record(&word("x"), Answer::Given(1)).unwrap();
        let q2 = After { w: "x".into(), up: given.clone() };
        assert!(!serde_json::to_string(&after.record(&q2, Answer::Given(true)).unwrap()).unwrap().contains("refusal"));
    }

    #[test]
    fn a_stored_row_re_serializes_to_itself() {
        let text = serde_json::to_string(&len("1").ask(&word("abc")).unwrap()).unwrap();
        let stored: Stored<u64> = serde_json::from_str(&text).unwrap();
        assert_eq!(serde_json::to_string(&stored).unwrap(), text);
    }

    #[test]
    fn blank_identity_part_refuses_to_build() {
        assert!(Function::new(crate_name!(), "len", "", len_v1).is_err());
        assert!(Attestor::<Word, u64>::human(crate_name!(), "", "g").is_err());
    }

    // A question about one word that rests on an upstream length answer and on a rules version.
    #[derive(Question)]
    #[question(kind = "t.judged.v1", output = bool)]
    struct Judged {
        word: String,
        #[question(upstream, about = Word(self.word.clone()))]
        len: Attestation<Word, u64>,
        #[question(state)]
        rules: Versioned<()>,
    }

    fn judge() -> Attestor<Judged, bool> {
        Attestor::service(crate_name!(), "judge", "1").unwrap()
    }

    fn q(len: &Attestation<Word, u64>, rules: &str) -> Judged {
        Judged { word: "abc".into(), len: len.clone(), rules: Versioned::new("rules", rules, ()).unwrap() }
    }

    #[test]
    fn basis_moves_are_basis_changed_not_different_question_or_attestor_changed() {
        let judge = judge();
        let up = len("1").ask(&word("abc")).unwrap();
        let made = judge.record(&q(&up, "r1"), Answer::Given(true)).unwrap();
        let stored: Stored<bool> = round_trip(&made);
        assert_eq!(stored.basis().upstreams().len(), 1);
        assert_eq!(stored.basis().states()[0].version(), "r1");

        assert!(stored.clone().into_current(&judge, &q(&up, "r1")).is_ok());
        // outside state moved
        let why = stored.clone().into_current(&judge, &q(&up, "r2")).unwrap_err();
        assert!(matches!(why, Rejection::BasisChanged { .. }));
        // a different question is still a wrong lookup, not a basis move
        let mut other_q = q(&up, "r1");
        other_q.word = "abd".into();
        assert!(matches!(stored.into_current(&judge, &other_q), Err(Rejection::DifferentQuestion(_))));
    }

    #[test]
    fn basis_changed_says_what_moved() {
        let judge = judge();
        let up = len("1").ask(&word("abc")).unwrap();
        let stored = round_trip(&judge.record(&q(&up, "r1"), Answer::Given(true)).unwrap());
        let Err(Rejection::BasisChanged { lost, gained, .. }) = stored.into_current(&judge, &q(&up, "r2")) else { panic!() };
        assert_eq!((lost.states().len(), gained.states().len()), (1, 1));
        assert_eq!((lost.states()[0].version(), gained.states()[0].version()), ("r1", "r2"));
        assert_eq!((lost.upstreams().len(), gained.upstreams().len()), (0, 0), "the answer it rests on did not move");
        let text = Rejection::<bool>::BasisChanged { stored: Box::new(round_trip(&judge.record(&q(&up, "r1"), Answer::Given(true)).unwrap())), lost, gained }.to_string();
        assert!(text.contains("rules@r1") && text.contains("rules@r2"), "{text}");
    }

    #[test]
    fn a_new_version_of_the_upstream_that_says_the_same_thing_leaves_the_row_current() {
        // Early cutoff: the upstream was re-made by v2 of the same function and came out the same.
        let judge = judge();
        let up1 = len("1").ask(&word("abc")).unwrap();
        let up2 = len("2").ask(&word("abc")).unwrap();
        assert_ne!(up1.attestor(), up2.attestor());
        assert_eq!(up1.answer_digest(), up2.answer_digest());
        let stored = round_trip(&judge.record(&q(&up1, "r1"), Answer::Given(true)).unwrap());
        assert!(stored.into_current(&judge, &q(&up2, "r1")).is_ok());
    }

    #[test]
    fn a_new_version_of_the_upstream_that_says_something_else_is_a_basis_move() {
        fn len_v3(w: &Word) -> Answer<u64> {
            Answer::Given(w.0.len() as u64 + 1)
        }
        let judge = judge();
        let up1 = len("1").ask(&word("abc")).unwrap();
        let up3 = Function::new(crate_name!(), "len", "3", len_v3).unwrap().ask(&word("abc")).unwrap();
        let stored = round_trip(&judge.record(&q(&up1, "r1"), Answer::Given(true)).unwrap());
        assert!(matches!(stored.into_current(&judge, &q(&up3, "r1")), Err(Rejection::BasisChanged { .. })));
    }

    #[test]
    fn another_role_saying_the_same_words_is_not_the_same_upstream() {
        // The swap: a summariser and a translator both answer "same words" about one page.
        fn translate(w: &Word) -> Answer<u64> {
            Answer::Given(w.0.len() as u64)
        }
        let judge = judge();
        let brief = len("1").ask(&word("abc")).unwrap();
        let translation = Function::new(crate_name!(), "translate", "1", translate).unwrap().ask(&word("abc")).unwrap();
        assert_eq!(brief.answer_digest(), translation.answer_digest());
        let stored = round_trip(&judge.record(&q(&brief, "r1"), Answer::Given(true)).unwrap());
        let why = stored.into_current(&judge, &q(&translation, "r1")).unwrap_err();
        let Rejection::BasisChanged { lost, gained, .. } = &why else { panic!("{why:?}") };
        assert_eq!(lost.upstreams()[0].role().name(), "len");
        assert_eq!(gained.upstreams()[0].role().name(), "translate");
    }

    #[test]
    fn a_person_and_a_model_are_different_roles_even_with_the_same_words() {
        let judge = judge();
        let by_rule = len("1").ask(&word("abc")).unwrap();
        let by_person = human("g1").record(&word("abc"), Answer::Given(3)).unwrap();
        let stored = round_trip(&judge.record(&q(&by_rule, "r1"), Answer::Given(true)).unwrap());
        assert!(matches!(stored.into_current(&judge, &q(&by_person, "r1")), Err(Rejection::BasisChanged { .. })));
        // but the person's guidelines moving is only a new version of the same role
        let by_person2 = human("g2").record(&word("abc"), Answer::Given(3)).unwrap();
        let stored = round_trip(&judge.record(&q(&by_person, "r1"), Answer::Given(true)).unwrap());
        assert!(stored.into_current(&judge, &q(&by_person2, "r1")).is_ok());
    }

    #[test]
    fn an_upstream_answer_that_says_something_else_is_a_basis_move() {
        // Same upstream attestor, same upstream question, a different answer (a re-draw).
        let draw: Attestor<Word, u64> = Attestor::service(crate_name!(), "draw", "1").unwrap();
        let a = draw.record(&word("abc"), Answer::Given(3)).unwrap();
        let b = draw.record(&word("abc"), Answer::Given(99)).unwrap();
        assert_eq!((a.question(), a.attestor()), (b.question(), b.attestor()));
        assert_ne!(a.answer_digest(), b.answer_digest());

        #[derive(Question)]
        #[question(kind = "t.judged-draw.v1", output = bool)]
        struct JudgedDraw {
            word: String,
            #[question(upstream, about = Word(self.word.clone()))]
            len: Attestation<Word, u64>,
        }
        let judge: Attestor<JudgedDraw, bool> = Attestor::service(crate_name!(), "judge-draw", "1").unwrap();
        let ask = |u: &Attestation<Word, u64>| JudgedDraw { word: "abc".into(), len: u.clone() };
        let stored = round_trip(&judge.record(&ask(&a), Answer::Given(true)).unwrap());
        assert!(matches!(stored.into_current(&judge, &ask(&b)), Err(Rejection::BasisChanged { .. })));
    }

    // Where an answer was held is part of what the answer rests on. Each of these is a question
    // with the same id on both sides (the field the answer sits in is not in the id: the id does
    // not move when the world does) and the same two answers in the same basis, only held in
    // different fields.
    fn id_equal_basis_moved<Q: Question>(a: &Q, b: &Q) -> (Basis, Basis) {
        let ((ia, ba), (ib, bb)) = (prepare(a).unwrap(), prepare(b).unwrap());
        assert_eq!(ia, ib, "same question");
        assert_ne!(ba, bb, "but not the same basis");
        (ba.minus(&bb), bb.minus(&ba))
    }

    #[test]
    fn two_fields_that_trade_answers_are_a_changed_basis() {
        #[derive(Question)]
        #[question(kind = "t.cmp.v1", output = String)]
        struct Cmp {
            about: String,
            #[question(upstream, about = Word("w".into()))]
            left: Attestation<Word, u64>,
            #[question(upstream, about = Word("w".into()))]
            right: Attestation<Word, u64>,
        }
        let (a, b) = (drew(1), drew(2));
        let cmp = |x: &Attestation<Word, u64>, y: &Attestation<Word, u64>| Cmp { about: "x".into(), left: x.clone(), right: y.clone() };
        let (lost, gained) = id_equal_basis_moved(&cmp(&a, &b), &cmp(&b, &a));
        assert_eq!(lost.upstreams().len(), 2);
        let paths = |b: &Basis| b.upstreams().iter().map(|l| l.path().to_owned()).collect::<Vec<String>>();
        assert_eq!((paths(&lost), paths(&gained)), (vec!["left".to_owned(), "right".to_owned()], vec!["left".to_owned(), "right".to_owned()]));

        // and through the door: a row made for (a, b) is not current for (b, a), and says which field moved
        let judge: Attestor<Cmp, String> = Attestor::service(crate_name!(), "which", "1").unwrap();
        let stored = round_trip(&judge.record(&cmp(&a, &b), Answer::Given("left".into())).unwrap());
        assert!(stored.clone().into_current(&judge, &cmp(&a, &b)).is_ok());
        let why = stored.into_current(&judge, &cmp(&b, &a)).unwrap_err();
        assert!(matches!(why, Rejection::BasisChanged { .. }));
        assert!(why.to_string().contains("left:") && why.to_string().contains("right:"), "{why}");
    }

    #[test]
    fn a_vec_of_answers_is_ordered_and_counted() {
        #[derive(Question)]
        #[question(kind = "t.pipeline.v1", output = ())]
        struct Pipeline {
            name: String,
            // One question per stage: how many stages there are is part of the question, which names what each answers.
            of: Vec<Word>,
            #[question(upstream, about = self.of.clone())]
            stages: Vec<Attestation<Word, u64>>,
        }
        let (a, b) = (drew(1), drew(2));
        let p = |v: &[&Attestation<Word, u64>]| Pipeline { name: "p".into(), of: v.iter().map(|_| word("w")).collect(), stages: v.iter().map(|x| (*x).clone()).collect() };
        id_equal_basis_moved(&p(&[&a, &b]), &p(&[&b, &a]));
        assert_ne!(QuestionId::from_question(&p(&[&a])), QuestionId::from_question(&p(&[&a, &a])), "the number of stages is in the question");
        assert_eq!(prepare(&p(&[&a, &b])).unwrap().1, prepare(&p(&[&a, &b])).unwrap().1);
        // a list shorter than the questions the question names is refused, not padded
        let short = Pipeline { name: "p".into(), of: vec![word("w"), word("w")], stages: vec![a.clone()] };
        assert!(QuestionId::from_question(&short).unwrap_err().to_string().contains("holds 1 answers, but this question names 2"));
    }

    #[test]
    fn an_option_that_moves_slot_is_a_changed_basis() {
        #[derive(Question)]
        #[question(kind = "t.sides.v1", output = ())]
        struct Sides {
            case: String,
            #[question(upstream, about = Word("exhibit".into()))]
            claimant: Option<Attestation<Word, u64>>,
            #[question(upstream, about = Word("exhibit".into()))]
            defendant: Option<Attestation<Word, u64>>,
        }
        let ex = len("1").ask(&word("exhibit")).unwrap();
        let (lost, gained) = id_equal_basis_moved(
            &Sides { case: "c".into(), claimant: Some(ex.clone()), defendant: None },
            &Sides { case: "c".into(), claimant: None, defendant: Some(ex.clone()) },
        );
        assert_eq!((lost.upstreams()[0].path(), gained.upstreams()[0].path()), ("claimant", "defendant"));
    }

    #[test]
    fn two_states_that_trade_values_are_a_changed_basis() {
        #[derive(Question)]
        #[question(kind = "t.convert.v1", output = ())]
        struct Convert {
            amount: u64,
            #[question(state)]
            from_rate: Versioned<u64>,
            #[question(state)]
            to_rate: Versioned<u64>,
        }
        let rate = |v: u64| Versioned::new("rate", "2026-10", v).unwrap();
        let (lost, gained) = id_equal_basis_moved(
            &Convert { amount: 1, from_rate: rate(1), to_rate: rate(4) },
            &Convert { amount: 1, from_rate: rate(4), to_rate: rate(1) },
        );
        assert_eq!((lost.states()[0].path(), gained.states()[0].path()), ("from_rate", "from_rate"));
    }

    #[test]
    fn a_state_that_holds_a_question_rests_on_what_that_question_rests_on() {
        #[derive(Question)]
        #[question(kind = "t.rulebook.v1", output = ())]
        struct Rulebook {
            name: String,
            #[question(upstream, about = Word("w".into()))]
            policy: Attestation<Word, u64>,
        }
        #[derive(Question)]
        #[question(kind = "t.score.v1", output = u64)]
        struct Score {
            item: String,
            #[question(state)]
            rules: Versioned<Rulebook>,
        }
        let (p1, p2) = (drew(1), drew(2));
        let q = |p: &Attestation<Word, u64>| Score {
            item: "i".into(),
            rules: Versioned::new("rules", "1", Rulebook { name: "r".into(), policy: p.clone() }).unwrap(),
        };
        let basis = prepare(&q(&p1)).unwrap().1;
        assert_eq!(basis.upstreams().len(), 1, "the value's own upstream is on the record");
        assert_eq!(basis.upstreams()[0].path(), "rules.policy");
        // the policy it rests on changed words while the label stayed: the row is not current
        let scorer: Attestor<Score, u64> = Attestor::service(crate_name!(), "scorer", "1").unwrap();
        let stored = round_trip(&scorer.record(&q(&p1), Answer::Given(1)).unwrap());
        assert!(matches!(stored.into_current(&scorer, &q(&p2)), Err(Rejection::BasisChanged { .. })));
    }

    #[test]
    fn the_members_of_a_set_are_told_apart_by_their_content() {
        #[derive(Question)]
        #[question(kind = "t.claim.v1", output = ())]
        struct Claim {
            label: String,
            #[question(upstream, about = Word("w".into()))]
            evidence: Attestation<Word, u64>,
        }
        // A set of questions needs an order; an answer has none of its own, so the claim says which it is by what it holds.
        impl Claim {
            fn key(&self) -> (&str, &AnswerDigest) {
                (&self.label, self.evidence.answer_digest())
            }
        }
        impl PartialEq for Claim {
            fn eq(&self, o: &Self) -> bool {
                self.key() == o.key()
            }
        }
        impl Eq for Claim {}
        impl PartialOrd for Claim {
            fn partial_cmp(&self, o: &Self) -> Option<core::cmp::Ordering> {
                Some(self.cmp(o))
            }
        }
        impl Ord for Claim {
            fn cmp(&self, o: &Self) -> core::cmp::Ordering {
                self.key().cmp(&o.key())
            }
        }
        #[derive(Question)]
        #[question(kind = "t.dossier.v1", output = ())]
        struct Dossier {
            case: String,
            claims: std::collections::BTreeSet<Claim>,
        }
        let (x, y) = (drew(1), drew(2));
        let claim = |label: &str, e: &Attestation<Word, u64>| Claim { label: label.into(), evidence: e.clone() };
        let d = |v: Vec<Claim>| Dossier { case: "c".into(), claims: v.into_iter().collect() };
        // the order of a set is not part of it
        let (ia, ba) = prepare(&d(vec![claim("a", &x), claim("b", &y)])).unwrap();
        let (ib, bb) = prepare(&d(vec![claim("b", &y), claim("a", &x)])).unwrap();
        assert_eq!((ia, ba), (ib, bb));
        // but which evidence belongs to which claim is
        id_equal_basis_moved(&d(vec![claim("a", &x), claim("b", &y)]), &d(vec![claim("a", &y), claim("b", &x)]));
    }

    #[test]
    fn an_unmarked_list_of_questions_files_what_each_rests_on_under_its_index() {
        #[derive(Question)]
        #[question(kind = "t.claim2.v1", output = ())]
        struct Claim2 {
            label: String,
            #[question(upstream, about = Word("w".into()))]
            evidence: Attestation<Word, u64>,
        }
        #[derive(Question)]
        #[question(kind = "t.best.v1", output = ())]
        struct Best {
            case: String,
            claims: Vec<Claim2>,
        }
        let (x, y) = (drew(1), drew(2));
        let claim = |label: &str, e: &Attestation<Word, u64>| Claim2 { label: label.into(), evidence: e.clone() };
        let best = |a: &Attestation<Word, u64>, b: &Attestation<Word, u64>| Best { case: "c".into(), claims: vec![claim("ana", a), claim("ben", b)] };
        let (lost, gained) = id_equal_basis_moved(&best(&x, &y), &best(&y, &x));
        let paths = |b: &Basis| b.upstreams().iter().map(|l| l.path().to_owned()).collect::<Vec<String>>();
        assert_eq!(paths(&lost), vec!["claims[0].evidence".to_owned(), "claims[1].evidence".to_owned()]);
        assert_eq!(paths(&gained), paths(&lost));
    }

    #[test]
    fn a_pair_files_each_side_apart() {
        #[derive(Question)]
        #[question(kind = "t.leaf.v1", output = ())]
        struct Leaf {
            label: String,
            #[question(upstream, about = Word("w".into()))]
            by: Attestation<Word, u64>,
        }
        #[derive(Question)]
        #[question(kind = "t.fork.v1", output = ())]
        struct Fork {
            case: String,
            two: (Leaf, Leaf),
        }
        let (x, y) = (drew(1), drew(2));
        let leaf = |label: &str, e: &Attestation<Word, u64>| Leaf { label: label.into(), by: e.clone() };
        let (lost, _) = id_equal_basis_moved(
            &Fork { case: "c".into(), two: (leaf("a", &x), leaf("b", &y)) },
            &Fork { case: "c".into(), two: (leaf("a", &y), leaf("b", &x)) },
        );
        assert_eq!(lost.upstreams().len(), 2);
    }

    #[test]
    fn rests_on_nothing_given_is_not_resting_on_it() {
        let up = len("1").ask(&word("abc")).unwrap();
        let made = judge().record(&q(&up, "r1"), Answer::Given(true)).unwrap();
        assert!(!made.basis().rests_on(&None::<Attestation<Word, u64>>));
        assert!(!made.basis().rests_on(&Vec::<Attestation<Word, u64>>::new()));
    }

    #[test]
    fn an_answer_set_ignores_order_and_repeats_and_nothing_else() {
        #[derive(Question)]
        #[question(kind = "t.compare.v1", output = ())]
        struct Compare {
            what: String,
            #[question(upstream, about = vec![Word("w".into())])]
            sides: AnswerSet<Attestation<Word, u64>>,
        }
        let (a, b) = (drew(1), drew(2));
        let c = |v: &[&Attestation<Word, u64>]| Compare { what: "w".into(), sides: v.iter().map(|x| (*x).clone()).collect() };
        assert_eq!(prepare(&c(&[&a, &b])).unwrap(), prepare(&c(&[&b, &a])).unwrap());
        assert_eq!(prepare(&c(&[&a, &b])).unwrap(), prepare(&c(&[&a, &b, &a])).unwrap());
        id_equal_basis_moved(&c(&[&a, &b]), &c(&[&a]));
        id_equal_basis_moved(&c(&[&a, &b]), &c(&[&a, &a]));
    }

    // The old bug: `#[question(upstream, set)]` on a `Vec` of answers gave `[x, y]` and `[y, x, x]` one
    // basis while a function was handed the `Vec` as built (the gauntlet's grading, recipe and address
    // programs), so a row computed for one was served as current for the other.
    #[test]
    fn a_function_over_an_answer_set_reads_what_the_basis_records() {
        #[derive(Question)]
        #[question(kind = "t.report.v1", output = (u64, u64))]
        struct Report {
            what: String,
            #[question(upstream, about = vec![Word("w".into())])]
            lines: AnswerSet<Attestation<Word, u64>>,
        }
        fn first_and_count(r: &Report) -> Answer<(u64, u64)> {
            Answer::Given((r.lines.iter().next().and_then(|l| l.given().copied()).unwrap_or(0), r.lines.len() as u64))
        }
        let f = Function::new(crate_name!(), "first-and-count", "1", first_and_count).unwrap();
        let (a, b) = (drew(1), drew(2));
        let report = |v: &[&Attestation<Word, u64>]| Report { what: "w".into(), lines: v.iter().map(|x| (*x).clone()).collect() };
        let stored = round_trip(&f.ask(&report(&[&a, &b])).unwrap());
        for same in [report(&[&b, &a]), report(&[&b, &a, &a])] {
            let fresh = f.ask(&same).unwrap();
            let served = stored.clone().into_current(&f, &same).expect("one question, one value");
            assert_eq!(served.given(), fresh.given(), "what is served is what a fresh ask gives");
        }
        assert!(matches!(stored.into_current(&f, &report(&[&a])), Err(Rejection::BasisChanged { .. })));
    }

    #[test]
    fn a_nested_question_brings_its_basis_along() {
        // Used to be: the parent recorded "rests on nothing" unless its author remembered to
        // call the child's basis by hand.
        #[derive(Question)]
        #[question(kind = "t.inner.v1", output = ())]
        struct Inner {
            label: String,
            #[question(upstream, about = Word("abc".into()))]
            up: Attestation<Word, u64>,
            #[question(state)]
            table: Versioned<()>,
        }
        #[derive(Question)]
        #[question(kind = "t.outer.v1", output = ())]
        struct Outer {
            inner: Inner,
        }
        let up = len("1").ask(&word("abc")).unwrap();
        let outer = Outer { inner: Inner { label: "i".into(), up: up.clone(), table: Versioned::new("table", "7", ()).unwrap() } };
        let basis = prepare(&outer).unwrap().1;
        assert_eq!((basis.upstreams().len(), basis.states().len()), (1, 1));
    }

    // The relation is written once, on the field, and checked wherever the question is turned into an id.
    #[derive(Question)]
    #[question(kind = "t.proofread.v1", output = bool)]
    struct Proofread {
        doc: Word,
        #[question(upstream, about = self.doc)]
        translation: Attestation<Word, u64>,
    }
    fn proofread(doc: &str, t: &Attestation<Word, u64>) -> Proofread {
        Proofread { doc: word(doc), translation: t.clone() }
    }

    #[test]
    fn a_question_cannot_rest_on_the_answer_to_another_question() {
        let on_p1 = len("1").ask(&word("p1")).unwrap();
        assert!(QuestionId::from_question(&proofread("p1", &on_p1)).is_ok());
        // Not an `Err` from a constructor somebody can skip: the question has no id, so every door refuses it.
        let e = QuestionId::from_question(&proofread("p2", &on_p1)).unwrap_err();
        assert!(e.to_string().contains("held in `translation` is about") && e.to_string().contains("but this question says"), "{e}");
        let judge: Attestor<Proofread, bool> = Attestor::service(crate_name!(), "proofread", "1").unwrap();
        let refused = judge.record(&proofread("p2", &on_p1), Answer::Given(true)).expect_err("refused before anything is stored");
        assert!(refused.to_string().contains("asking again will not change that"), "asking again is the same refusal");
        let stored = round_trip(&judge.record(&proofread("p1", &on_p1), Answer::Given(true)).unwrap());
        assert!(matches!(stored.clone().into_current(&judge, &proofread("p2", &on_p1)), Err(Rejection::DifferentQuestion(_))));
        assert!(stored.into_current(&judge, &proofread("p1", &on_p1)).is_ok());
    }

    #[test]
    fn what_an_answer_is_about_can_be_a_part_of_the_question_or_an_id_it_carries() {
        // a projection: the memo is about the page, and the question names a span of the page
        #[derive(Question)]
        #[question(kind = "t.span.v1", output = ())]
        struct Span {
            page: String,
            start: u64,
            #[question(upstream, about = Word(self.page.clone()))]
            memo: Attestation<Word, u64>,
        }
        let memo = len("1").ask(&word("page-1")).unwrap();
        assert!(QuestionId::from_question(&Span { page: "page-1".into(), start: 0, memo: memo.clone() }).is_ok());
        assert!(QuestionId::from_question(&Span { page: "page-2".into(), start: 0, memo: memo.clone() }).is_err());
        // an id the question carries (a withdrawal names the question of what it withdraws)
        #[derive(Question)]
        #[question(kind = "t.withdraw.v1", output = ())]
        struct Withdraw {
            of_input: QuestionId,
            #[question(upstream, about = self.of_input)]
            target: Attestation<Word, u64>,
        }
        assert!(QuestionId::from_question(&Withdraw { of_input: *memo.question(), target: memo.clone() }).is_ok());
        assert!(QuestionId::from_question(&Withdraw { of_input: QuestionId::from_question(&word("other")).unwrap(), target: memo.clone() }).is_err());
    }

    #[test]
    fn a_question_that_rests_on_answers_is_named_by_its_own_fields() {
        // `Judged` rests on a length answer and on a rules version. A later stage that holds an answer to `Judged` says what
        // it is about with `Judged::named(word)`: no length answer, no rules state to build, and none of them enters its basis.
        #[derive(Question)]
        #[question(kind = "t.after-judged.v1", output = bool)]
        struct After {
            word: String,
            #[question(upstream, about = Judged::named(self.word.clone()))]
            ruling: Attestation<Judged, bool>,
        }
        let up = len("1").ask(&word("abc")).unwrap();
        let full = q(&up, "r1");
        assert_eq!(Judged::named("abc".into()).id, QuestionId::from_question(&full));
        let said = judge().record(&full, Answer::Given(true)).unwrap();
        let after = |w: &str| After { word: w.into(), ruling: said.clone() };
        assert!(QuestionId::from_question(&after("abc")).is_ok());
        assert!(QuestionId::from_question(&after("abd")).is_err(), "the ruling of another word");
        assert_eq!(prepare(&after("abc")).unwrap().1.upstreams().len(), 1, "only the ruling is on the basis, not what it rested on");
        assert_eq!(prepare(&after("abc")).unwrap().1.states().len(), 0);
    }

    #[test]
    fn a_question_can_borrow_the_answer_it_rests_on() {
        // the question does not own a copy when no function reads the answer; the check and the basis are the same
        #[derive(Question)]
        #[question(kind = "t.borrows.v1", output = ())]
        struct Borrows<'a> {
            word: String,
            #[question(upstream, about = Word(self.word.clone()))]
            len: &'a Attestation<Word, u64>,
        }
        let up = len("1").ask(&word("abc")).unwrap();
        let ok = Borrows { word: "abc".into(), len: &up };
        let basis = prepare(&ok).unwrap().1;
        assert_eq!((basis.upstreams().len(), basis.upstreams()[0].path()), (1, "len"));
        assert!(basis.rests_on(&up));
        assert!(QuestionId::from_question(&Borrows { word: "abd".into(), len: &up }).is_err());
    }

    #[test]
    fn an_option_is_about_the_one_question_when_present_and_nothing_when_absent() {
        #[derive(Question)]
        #[question(kind = "t.maybe.v1", output = ())]
        struct Maybe {
            doc: Word,
            #[question(upstream, about = self.doc)]
            pick: Option<Attestation<Word, u64>>,
        }
        let a = len("1").ask(&word("a")).unwrap();
        assert!(QuestionId::from_question(&Maybe { doc: word("a"), pick: None }).is_ok());
        assert!(QuestionId::from_question(&Maybe { doc: word("a"), pick: Some(a.clone()) }).is_ok());
        assert!(QuestionId::from_question(&Maybe { doc: word("b"), pick: Some(a) }).is_err());
    }

    #[test]
    fn an_answer_set_is_about_a_set_of_questions_and_a_list_about_a_list() {
        #[derive(Question)]
        #[question(kind = "t.both.v1", output = ())]
        struct Both {
            docs: Vec<Word>,
            #[question(upstream, about = self.docs.clone())]
            set: AnswerSet<Attestation<Word, u64>>,
            #[question(upstream, about = self.docs.clone())]
            list: Vec<Attestation<Word, u64>>,
        }
        let l = len("1");
        let (a, b) = (l.ask(&word("a")).unwrap(), l.ask(&word("b")).unwrap());
        let ok = |docs: &[&str], set: &[&Attestation<Word, u64>], list: &[&Attestation<Word, u64>]| Both {
            docs: docs.iter().map(|d| word(d)).collect(),
            set: set.iter().map(|x| (*x).clone()).collect(),
            list: list.iter().map(|x| (*x).clone()).collect(),
        };
        assert!(QuestionId::from_question(&ok(&["a", "b"], &[&b, &a], &[&a, &b])).is_ok(), "a set is in any order");
        assert!(QuestionId::from_question(&ok(&["a", "b"], &[&a, &b], &[&b, &a])).is_err(), "a list is by position");
        assert!(QuestionId::from_question(&ok(&["a", "b"], &[&a], &[&a, &b])).is_err(), "a set missing a question it names");
        let e = QuestionId::from_question(&ok(&["a", "b"], &[&a, &b], &[&a, &b, &b])).unwrap_err().to_string();
        assert!(e.contains("`list` holds 3 answers, but this question names 2"), "{e}");
    }

    #[test]
    fn a_wrong_answer_deep_in_a_question_says_where() {
        #[derive(Question)]
        #[question(kind = "t.deep.v1", output = ())]
        struct Deep {
            items: Vec<Proofread>,
            #[question(state)]
            held: Versioned<Proofread>,
        }
        let on_p1 = len("1").ask(&word("p1")).unwrap();
        let e = QuestionId::from_question(&Deep { items: vec![proofread("p1", &on_p1), proofread("p2", &on_p1)], held: Versioned::new("v", "1", proofread("p1", &on_p1)).unwrap() })
            .unwrap_err()
            .to_string();
        assert!(e.contains("`items[1].translation`"), "{e}");
    }

    #[test]
    fn a_state_that_is_itself_a_wrong_question_makes_the_question_wrong() {
        #[derive(Question)]
        #[question(kind = "t.holds.v1", output = ())]
        struct Holds {
            id: String,
            #[question(state)]
            rules: Versioned<Proofread>,
        }
        let on_p1 = len("1").ask(&word("p1")).unwrap();
        let held = |doc: &str| Holds { id: "i".into(), rules: Versioned::new("rules", "1", proofread(doc, &on_p1)).unwrap() };
        assert!(QuestionId::from_question(&held("p1")).is_ok());
        let e = QuestionId::from_question(&held("p2")).unwrap_err().to_string();
        assert!(e.contains("`rules.translation`"), "{e}");
    }

    #[test]
    fn a_different_value_under_a_reused_version_is_a_basis_change() {
        #[derive(Question)]
        #[question(kind = "t.read.v1", output = bool)]
        struct Read {
            word: String,
            #[question(state)]
            table: Versioned<u64>,
        }
        let r: Attestor<Read, bool> = Attestor::service(crate_name!(), "r", "1").unwrap();
        let q = |v: u64| Read { word: "x".into(), table: Versioned::new("table", "7", v).unwrap() };
        let made = r.record(&q(1), Answer::Given(true)).unwrap();
        let stored: Stored<bool> = round_trip(&made);
        assert!(stored.clone().into_current(&r, &q(1)).is_ok());
        assert!(matches!(stored.into_current(&r, &q(2)), Err(Rejection::BasisChanged { .. })), "the version label was reused; the value moved");
    }

    #[test]
    fn a_blank_state_version_cannot_be_built() {
        assert!(Versioned::new("rules", " ", ()).is_err());
        assert!(Versioned::new("", "1", ()).is_err());
    }

    #[test]
    fn rests_on_names_the_exact_upstream() {
        let up = len("1").ask(&word("abc")).unwrap();
        let made = judge().record(&q(&up, "r1"), Answer::Given(true)).unwrap();
        assert!(made.basis().rests_on(&up));
        assert!(!made.basis().rests_on(&len("1").ask(&word("abcd")).unwrap()));
    }

    #[test]
    fn a_reader_checks_after_its_attestor_is_gone() {
        let judge = judge();
        let up = len("1").ask(&word("abc")).unwrap();
        let stored = round_trip(&judge.record(&q(&up, "r1"), Answer::Given(true)).unwrap());
        let reader = Reader::clone(&judge);
        drop(judge);
        assert!(stored.into_current(&reader, &q(&up, "r1")).is_ok());
    }

    #[test]
    fn rejections_say_why_in_words() {
        let (v1, v2) = (len("1"), len("2"));
        let stored = round_trip(&v1.ask(&word("abc")).unwrap());
        let changed = stored.clone().into_current(&v2, &word("abc")).unwrap_err().to_string();
        assert!(changed.contains("not today's attestor"), "{changed}");
        let wrong = stored.clone().into_current(&v1, &word("abd")).unwrap_err().to_string();
        assert!(wrong.contains("not the question asked"), "{wrong}");
        assert!(format!("{:?}", stored.into_current(&v2, &word("abc")).unwrap_err()).starts_with("AttestorChanged"));
    }

    // A question names its answer type, so each answer type tried here gets a question of its own.
    macro_rules! refusal {
        ($t:ty, $a:expr) => {{
            #[derive(Question)]
            #[question(kind = "t.any.v1", output = $t)]
            struct Any(u8);
            let who: Attestor<Any, $t> = Attestor::service(crate_name!(), "any", "1").unwrap();
            who.record(&Any(1), $a).err().expect("refused")
        }};
    }

    #[test]
    fn an_answer_that_would_not_read_back_as_itself_is_refused_before_it_is_stored() {
        // JSON has one null for both `Some(None)` and `None`.
        let e = refusal!(Option<Option<u64>>, Answer::Given(Some(None::<u64>)));
        assert!(e.to_string().contains("same value"), "{e}");
        // An untagged enum reads its first variant that fits, so one variant reads back as another.
        #[derive(Serialize, Deserialize, PartialEq)]
        #[serde(untagged)]
        enum Label {
            Person(String),
            Town(String),
        }
        let e = refusal!(Label, Answer::Given(Label::Town("Ada".into())));
        assert!(e.to_string().contains("same value"), "{e}");
        // A map JSON cannot write.
        let map: std::collections::BTreeMap<(u8, u8), u8> = [((1, 2), 3)].into();
        let e = refusal!(std::collections::BTreeMap<(u8, u8), u8>, Answer::Given(map));
        assert!(e.to_string().contains("written as JSON"), "{e}");
        // A float JSON cannot hold.
        let _ = refusal!(f64, Answer::Given(f64::NAN));
        // The answers of an ordinary type are untouched, and a refusal is an answer.
        let ok: Attestor<MaybeWord, Option<u64>> = Attestor::service(crate_name!(), "ok", "1").unwrap();
        assert!(ok.record(&MaybeWord("a".into()), Answer::Given(None)).is_ok());
        assert!(ok.record(&MaybeWord("a".into()), Answer::Declined { detail: "no".into() }).is_ok());
    }

    #[test]
    fn a_refused_answer_says_that_asking_again_will_not_change_it() {
        let refused = refusal!(f64, Answer::Given(f64::INFINITY));
        assert!(refused.to_string().contains("asking again will not change that"), "{refused}");
    }

    #[allow(dead_code, reason = "a compile-time check: the derive must expand on a plain value; it is never called")]
    fn encode_is_derivable_on_plain_values() {
        #[derive(Encode)]
        struct Plain {
            a: u64,
            b: Option<String>,
        }
        let _ = Plain { a: 1, b: None };
    }

    #[test]
    fn a_state_name_or_version_has_the_same_tidiness_rule_as_every_other_identifier() {
        for bad in ["2 ", " 2", "2\n", "2\0", ""] {
            assert!(Versioned::new("rules", bad, ()).is_err(), "{bad:?}");
        }
        assert!(Versioned::new("rules\t", "1", ()).is_err());
        assert!(Versioned::new("rules", "2026-10-03T12:00:00Z", ()).is_ok());
    }

    #[test]
    fn a_stored_basis_names_the_field_and_a_row_without_one_is_refused() {
        let up = len("1").ask(&word("abc")).unwrap();
        let made = judge().record(&q(&up, "r1"), Answer::Given(true)).unwrap();
        let j = serde_json::to_value(&made).unwrap();
        assert_eq!(j["basis"]["upstream"][0]["path"], "len");
        assert_eq!(j["basis"]["state"][0]["path"], "rules");
        let mut blank = j.clone();
        blank["basis"]["upstream"][0]["path"] = "".into();
        assert!(serde_json::from_value::<Stored<bool>>(blank).is_err());
        let mut without = j.clone();
        without["basis"]["state"][0].as_object_mut().unwrap().remove("path");
        assert!(serde_json::from_value::<Stored<bool>>(without).is_err());
        // a role in a stored basis is a claim, and a claim with a blank part is refused at read
        for part in ["kind", "crate_name", "name"] {
            let mut blank_role = j.clone();
            blank_role["basis"]["upstream"][0]["role"][part] = " ".into();
            assert!(serde_json::from_value::<Stored<bool>>(blank_role).is_err(), "{part}");
        }
    }

    #[test]
    fn ordinary_floats_are_not_refused_at_the_door() {
        // Without serde_json's `float_roundtrip` a tenth or more of random floats parse one ULP off and are refused for good.
        let f: Attestor<FloatWord, f64> = Attestor::service(crate_name!(), "fl", "1").unwrap();
        let mut state = 0x9E37_79B9_7F4A_7C15u64;
        let mut refused = 0;
        for _ in 0..3000 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let v = f64::from_bits(state);
            if v.is_finite() && f.record(&FloatWord("x".into()), Answer::Given(v)).is_err() {
                refused += 1;
            }
        }
        assert_eq!(refused, 0);
    }
}
