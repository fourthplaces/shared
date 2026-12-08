use crate::answer::Answer;
use crate::attestation::{Attestation, WrongQuestion};
use crate::canon::Unrecordable;
use crate::encoding::{prepare, Question};
use crate::identity::{AttestorId, CrateName, Identity, IdentityError};
use core::fmt;
use core::marker::PhantomData;
use core::ops::Deref;
use serde::de::DeserializeOwned;
use serde::Serialize;

/// `record` (or a [`Function`]'s `ask`) refused: no [`Attestation`] was produced, and asking again with
/// the same answer gives the same refusal. It is what the library finds wrong with the answer or the
/// question, never an outage: the library runs no call that can fail for a reason outside the data.
///
/// * an answer that **cannot be recorded**: a NaN, an answer that does not read back as the value it
///   was, an answer type JSON cannot write;
/// * a question that holds an answer about something other than what it says (`WrongQuestion`).
///
/// Distinct from [`Answer::Declined`]: a refusal here yields no [`Attestation`], so nothing is stored
/// and the question stays open. A crate that calls a model sorts its own call's failures (a network
/// error, a spent budget) in its own error type, before it gets here.
#[derive(Debug)]
pub struct RecordFailed {
    cause: Box<dyn std::error::Error + Send + Sync>,
}

impl RecordFailed {
    pub(crate) fn unrecordable(e: Unrecordable) -> RecordFailed {
        RecordFailed { cause: Box::new(e) }
    }

    /// The question holds an answer about something other than what it says: nothing was asked, nothing
    /// is paid for, and asking again with the same question is the same refusal.
    pub(crate) fn malformed(e: WrongQuestion) -> RecordFailed {
        RecordFailed { cause: Box::new(e) }
    }
}

impl fmt::Display for RecordFailed {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "no attestation was produced, and asking again will not change that: {}", self.cause)
    }
}

impl std::error::Error for RecordFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&*self.cause)
    }
}

/// A model, spelled out. Every field is part of who answers; there is nothing else.
///
/// The prompt is a `const` you also send. Build the identity from it and send the same text, and
/// what you sent cannot differ from what the id says you sent.
///
/// ```
/// use attest::ModelConfig;
/// const PROMPT: &str = "Classify the ticket.";
/// let m = ModelConfig {
///     name: "triage",
///     model: "some-model-2025-06-01",
///     prompt: PROMPT,
///     schema: r#"{"enum":["urgent","routine"]}"#,
///     prompt_digest: "3f9a0c",
///     parameters: &[("temperature", "0")],
/// };
/// # let _ = m;
/// ```
#[derive(Clone, Copy, Debug)]
pub struct ModelConfig<'a> {
    /// What this model is for ("triage"): its role. An answer that rests on this model's answer
    /// rests on the answer of *this role*, whichever prompt or model gives it this month, so
    /// give two models two names: one name is one role.
    pub name: &'static str,
    /// The string the owner puts in the id for "which model": the provider's dated identifier (a new release then moves the id), or a
    /// fixed label of the owner's own, which is what every caller written so far passes. It is hashed either way; this crate cannot tell which.
    pub model: &'a str,
    /// The full prompt text, system prompt and examples included. `'static` on purpose: a `const`
    /// or an `include_str!`. A prompt built per question (`format!`) does not compile, because it
    /// would make one attestor, and one registry row, per question; put what varies in the question.
    pub prompt: &'static str,
    /// The output schema, as text. `'static` for the same reason as the prompt.
    pub schema: &'static str,
    /// The prompt's own digest as its owner computes it (the one that leaves the model out), hashed into the id like any other
    /// part. Required, so a model attestor always has one: a store that records which prompt an answer came from reads it back
    /// with [`Identity::prompt_digest`](crate::Identity::prompt_digest) and never has to be told it twice. It is a part of who
    /// answers, so a prompt edit that moves it is another attestor. A `parameters` entry named `prompt_digest` is refused.
    pub prompt_digest: &'a str,
    /// Every other knob that can change output (temperature, seed, max tokens, the version of
    /// the code that renders the question into the message), as text. A key twice is refused.
    pub parameters: &'a [(&'a str, &'a str)],
}

/// What "is this stored row still good" needs from an attestor, and nothing else: its id, its
/// identity and its types. It cannot ask and it cannot record, so code that only checks rows
/// cannot put words in anyone's mouth.
///
/// Pass `&attestor` where a `&Reader` is expected (an [`Attestor`] and a [`Function`] deref to
/// their reader), or take an owned one with `Reader::clone(&attestor)`. Cloning is cheap.
///
/// ```compile_fail
/// // A reader has no `record`: checking code cannot write.
/// # use attest::*;
/// # #[derive(Question)] #[question(kind = "q", output = u8)] struct Q;
/// fn f(r: &Reader<Q, u8>) { let _ = r.record(&Q, Answer::Given(1)); }
/// ```
pub struct Reader<Q: Question, A> {
    identity: Identity,
    id: AttestorId,
    _p: PhantomData<fn(&Q) -> A>,
}

impl<Q: Question, A> Reader<Q, A> {
    fn of(identity: Identity) -> Self {
        Reader { id: identity.id(), identity, _p: PhantomData }
    }

    /// The id every attestation from this attestor carries.
    pub fn id(&self) -> &AttestorId {
        &self.id
    }

    /// What `id` was derived from. The id is a hash and cannot be read back, so write this
    /// down once per id (it serializes) if anyone will ever ask "which prompt was that?" or
    /// "what changed between these two attestors?".
    pub fn identity(&self) -> &Identity {
        &self.identity
    }
}

impl<Q: Question, A> Clone for Reader<Q, A> {
    fn clone(&self) -> Self {
        Reader { identity: self.identity.clone(), id: self.id, _p: PhantomData }
    }
}

impl<Q: Question, A> fmt::Debug for Reader<Q, A> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Reader({})", self.id)
    }
}

/// A pure function of the question, at a version you bump when its behaviour changes: the one
/// kind of attestor the library can run, so it has [`ask`](Function::ask) and no `record`.
///
/// It is a function pointer (a closure that captures nothing is one): a setting, a client or a
/// counter cannot hide in it, because it cannot be reached. Whatever it reads is in the
/// question.
///
/// ```
/// use attest::{crate_name, Answer, Function, Question};
///
/// #[derive(Question)]
/// #[question(kind = "example.sentence.v1", output = u64)]
/// struct Sentence(String);
///
/// let words = Function::new(crate_name!(), "word-count", "1", |s: &Sentence| {
///     Answer::Given(s.0.split_whitespace().count() as u64)
/// })?;
/// let answer = words.ask(&Sentence("the quick brown fox".into()))?;
/// assert_eq!(answer.given(), Some(&4));
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
///
/// A function cannot be handed an answer:
///
/// ```compile_fail
/// # use attest::*;
/// # #[derive(Question)] #[question(kind = "q", output = u8)] struct Q;
/// fn f(w: &Function<Q, u8>) { let _ = w.record(&Q, Answer::Given(1)); }
/// ```
pub struct Function<Q: Question, A> {
    reader: Reader<Q, A>,
    f: fn(&Q) -> Answer<A>,
}

impl<Q: Question<Output = A>, A: Serialize + DeserializeOwned + PartialEq> Function<Q, A> {
    /// `name` is `'static`: written in the code, never built per question. The `version` is data (a
    /// counter, a date, a hash of the file the function is written from).
    pub fn new(crate_name: CrateName, name: &'static str, version: &str, f: fn(&Q) -> Answer<A>) -> Result<Self, IdentityError> {
        Ok(Function { reader: Reader::of(Identity::function(crate_name, name, version)?), f })
    }

    /// Run the function and stamp the result with this attestor's id and the question's id.
    ///
    /// `Err` only when the answer cannot be recorded, and then for good (a NaN, or an answer that
    /// does not read back as itself); nothing exists to store.
    pub fn ask(&self, question: &Q) -> Result<Attestation<Q, A>, RecordFailed> {
        let (question_id, basis) = prepare(question).map_err(RecordFailed::malformed)?;
        let answer = (self.f)(question);
        Attestation::mint(question_id, &self.reader.identity, self.reader.id, basis, answer).map_err(RecordFailed::unrecordable)
    }
}

/// Who answers questions of type `Q` with answers of type `A` when the answer is obtained
/// elsewhere (an async client, a person, a vendor) and handed to [`record`](Attestor::record):
/// the library never runs it, so it has no `ask`. With [`Function`] it is the only source of
/// fresh [`Attestation`]s.
///
/// | constructor | the answer comes from |
/// |---|---|
/// | [`model`](Attestor::model) | a model you called |
/// | [`human`](Attestor::human) | a person |
/// | [`service`](Attestor::service) | a vendor's API |
///
/// These are three ways of writing one thing: an [`Identity`] (a kind label, the crate, a name and
/// the parts that could change the answers). The crate has no list of kinds to keep in step.
///
/// There is no constructor for "several attestors run as one" (a cascade, a vote, a pipeline). An
/// answer made from other answers is a [`Function`] over a question that rests on them, so when
/// one of them is drawn again the answer is noticed as stale, and when one is re-asked and says
/// the same thing nothing below it moves.
///
/// Whoever holds a `&Attestor` can put words in its mouth, so keep it private to the code that
/// really obtains the answer, and hand checking code a [`Reader`]. (Because an `Attestor` derefs
/// to its `Reader`, `attestor.clone()` is the Reader's clone: share an attestor by reference or
/// in an `Arc`.)
///
/// A model cannot be asked (the library never runs one):
///
/// ```compile_fail
/// # use attest::*;
/// # #[derive(Question)] #[question(kind = "q", output = u8)] struct Q;
/// fn f(m: &Attestor<Q, u8>) { let _ = m.ask(&Q); }
/// ```
pub struct Attestor<Q: Question, A> {
    reader: Reader<Q, A>,
}

// The tie to `Q::Output` is what makes one question answered in one type: an `Attestor<Item, Dollars>` for an
// `Item` whose answer is `Cents` does not compile.
impl<Q: Question<Output = A>, A: Serialize + DeserializeOwned + PartialEq> Attestor<Q, A> {
    /// A model you call yourself and whose answer you [`record`](Attestor::record).
    pub fn model(crate_name: CrateName, m: ModelConfig<'_>) -> Result<Self, IdentityError> {
        Ok(Attestor { reader: Reader::of(Identity::model(crate_name, &m)?) })
    }

    /// A person, working to one version of the guidelines. The `labeller` is data (a stable
    /// pseudonymous id).
    pub fn human(crate_name: CrateName, labeller: &str, guidelines: &str) -> Result<Self, IdentityError> {
        Ok(Attestor { reader: Reader::of(Identity::human(crate_name, labeller, guidelines)?) })
    }

    /// A vendor's API at one version. What a request carries is in the question.
    pub fn service(crate_name: CrateName, name: &'static str, version: &str) -> Result<Self, IdentityError> {
        Ok(Attestor { reader: Reader::of(Identity::service(crate_name, name, version)?) })
    }

    /// Stamp an answer obtained elsewhere as this attestor's. `Err` when the answer cannot be
    /// recorded (see [`RecordFailed`]); nothing is stored then.
    pub fn record(&self, question: &Q, answer: Answer<A>) -> Result<Attestation<Q, A>, RecordFailed> {
        let (question_id, basis) = prepare(question).map_err(RecordFailed::malformed)?;
        Attestation::mint(question_id, &self.reader.identity, self.reader.id, basis, answer).map_err(RecordFailed::unrecordable)
    }
}

/// An attestor stands where a reader is wanted (`&attestor` is a `&Reader`), and an owned reader to
/// hand to checking code is `Reader::clone(&attestor)`: there is one way to get one, and a plain
/// `attestor.clone()` is that same call, so it cannot hand out a second attestor by accident.
macro_rules! reads {
    ($($t:ident),*) => {$(
        impl<Q: Question, A> Deref for $t<Q, A> {
            type Target = Reader<Q, A>;
            fn deref(&self) -> &Reader<Q, A> {
                &self.reader
            }
        }
        impl<Q: Question, A> fmt::Debug for $t<Q, A> {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}({})", stringify!($t), self.reader.id)
            }
        }
    )*};
}
reads!(Function, Attestor);
