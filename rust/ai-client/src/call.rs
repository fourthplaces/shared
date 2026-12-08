//! One call, as the caller holds it before it is awaited. Every verb on `AiClient` returns the same `Call`; options are chain steps
//! (`.validate(f)`), never a verb per option. A `Call` nobody awaits pays nothing, which `#[must_use]` says.
//!
//! The marker types (`Json`, `Decide`, `Embed`, `Transcribe`, `Chat`) are public in a private module: they appear in signatures and cannot be
//! named, so `ai.embed(..).tool(..)` and `ai.json(..).tool(..)` do not exist and a caller cannot make a sixth kind of call.

use std::future::{Future, IntoFuture};
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::Arc;

use budget::PaidRef;

use crate::answer::{Answered, JobReason, Trouble, Unanswered};
use crate::models::Model;
use crate::seal::{self, Reasoned};
use crate::tool::{ErasedTool, Tool, Wrapped};

pub(crate) use kinds::{Chat, Decide, Embed, Json, Transcribe};

mod kinds {
    use std::marker::PhantomData;

    pub struct Json<O>(PhantomData<fn() -> O>);
    pub struct Decide<C>(PhantomData<fn() -> C>);
    pub struct Embed;
    pub struct Transcribe;
    pub struct Chat<O>(PhantomData<fn() -> O>);
}

/// A kind of call: what it answers with and how it can end. Sealed.
pub trait Job: seal::Job {
    type Answer;
    type Reason: JobReason;
}

/// The kinds of call whose answer is text a model wrote, which a caller's check can read (`json`, `chat`).
pub trait Written: Job {}

impl<O> seal::Job for Json<O> {}
impl<O> Job for Json<O> {
    type Answer = O;
    type Reason = crate::answer::Reason;
}
impl<O> Written for Json<O> {}

impl<C> seal::Job for Decide<C> {}
impl<C> Job for Decide<C> {
    type Answer = C;
    type Reason = crate::answer::Reason;
}

impl seal::Job for Embed {}
impl Job for Embed {
    type Answer = crate::embed::Vectors;
    type Reason = crate::answer::EmbedReason;
}

impl<O> seal::Job for Chat<O> {}
impl<O> Job for Chat<O> {
    type Answer = O;
    type Reason = crate::chat::ChatReason;
}
impl<O> Written for Chat<O> {}

impl seal::Job for Transcribe {}
impl Job for Transcribe {
    type Answer = crate::transcribe::Transcript;
    type Reason = crate::answer::TranscribeReason;
}

pub(crate) type Reply<K> = Result<Answered<<K as Job>::Answer>, Unanswered<<K as Job>::Reason>>;
pub(crate) type Boxed<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The caller's check over a decoded answer. `+ 'a` so it may borrow a local; `Send + Sync` so the call can run on a spawned task.
pub(crate) type Validate<'a, A> = Box<dyn Fn(&A) -> Result<(), String> + Send + Sync + 'a>;

/// What the chain steps put on a call, handed to the engine when the call is awaited.
pub(crate) struct Plumbing<'a, K: Job> {
    pub(crate) validate: Option<Validate<'a, K::Answer>>,
    pub(crate) observer: Option<Arc<dyn Observer>>,
    pub(crate) tools: Vec<Box<dyn ErasedTool + 'a>>,
}

type Launch<'a, K> = Box<dyn FnOnce(Plumbing<'a, K>) -> Boxed<'a, Reply<K>> + Send + 'a>;

/// Names the closure's type for the compiler, which cannot infer the higher-ranked signature through a `Box`.
pub(crate) fn erase<'a, K: Job>(f: impl FnOnce(Plumbing<'a, K>) -> Boxed<'a, Reply<K>> + Send + 'a) -> Launch<'a, K> {
    Box::new(f)
}

/// An inert call. `.await` pays. It is `IntoFuture` and not a `Future`: `.instrument(span)` needs `.into_future()` first.
///
/// A `Call` is a boxed `dyn Future + Send`, so each verb promises `Send` in its own bounds. Bound to a `let` over a temporary input it does
/// not compile (E0716: `let call = ai.json(&P, &In { .. }, s);`); chain it in one expression, or bind the input first.
#[must_use = "a call pays nothing until it is awaited"]
pub struct Call<'a, K: Job> {
    run: Launch<'a, K>,
    validate: Option<Validate<'a, K::Answer>>,
    observer: Option<Arc<dyn Observer>>,
    tools: Vec<Box<dyn ErasedTool + 'a>>,
}

impl<'a, K: Job> Call<'a, K> {
    pub(crate) fn new(run: Launch<'a, K>) -> Self {
        Call { run, validate: None, observer: None, tools: Vec::new() }
    }
}

impl<'a, K: Job> IntoFuture for Call<'a, K> {
    type Output = Reply<K>;
    type IntoFuture = Boxed<'a, Reply<K>>;

    fn into_future(self) -> Self::IntoFuture {
        (self.run)(Plumbing { validate: self.validate, observer: self.observer, tools: self.tools })
    }
}

impl<'a, K: Job> Call<'a, K> {
    /// Watch the call: the observer sees each receipt when it is booked and each step the call takes. It cannot stop or change anything. It is
    /// owned by the task that pays (`'static`), because a caller dropped at its own time limit would otherwise never learn of a row that was
    /// booked after it left. A second `.observer` replaces the first.
    pub fn observer(mut self, observer: impl Observer + 'static) -> Self {
        self.observer = Some(Arc::new(observer));
        self
    }
}

impl<'a, O> Call<'a, Chat<O>> {
    /// A tool the model may call. The same one step whether the tool is a Rust type or its schema arrived at run time. `+ 'a`: a tool may borrow the caller's gate or
    /// sink. A `Call` nobody awaits pays nothing, and adds nothing: tools are read when the chat runs.
    pub fn tool(mut self, tool: impl Tool + 'a) -> Self {
        self.tools.push(Box::new(Wrapped::new(tool)));
        self
    }
}

impl<'a, K: Written> Call<'a, K> {
    /// The caller's check over the answer once it has decoded, for what the answer's type cannot say, such as a value that must be one the input
    /// held. `Err(why)` is judged exactly like a reply that did not match the schema: the model is shown `why` and asked once more, then the next
    /// model on the list is asked, and a list that ends with every reply refused is `Unreadable`. Every paid ask's receipt is kept. Write `why`
    /// about what the model wrote, because the model reads it. Not a Jev `Check`: nothing here asks Jev, and the check runs in the caller's
    /// process, free, on each decoded answer. A second `.validate` replaces the first.
    pub fn validate(mut self, check: impl Fn(&K::Answer) -> Result<(), String> + Send + Sync + 'a) -> Self {
        self.validate = Some(Box::new(check));
        self
    }
}

/// Watch only: it cannot stop, skip or change anything, so it cannot change a run by accident. It must not block: the paying task calls it before it hands
/// the reply over, so what it costs, the caller pays.
///
/// A panic in it is caught where the task calls it and logged as `ai_client.observer_panicked`, and the paid reply is still handed over. Uncaught, the task
/// would die and the caller would get `AttemptLost` for a reply that was paid for, which is an observer changing the result.
pub trait Observer: Send + Sync + 'static {
    fn observe(&self, event: &CallEvent<'_>);
}

/// What a call did, in order. `request` is one ask of the model list: `json` 1; `decide` up to 2 (Jev, then the fallback prompt); `embed` 1; `transcribe` 1; a chat up
/// to `max_requests`, counted across resumes by the replies already in its history. A request can cost several paid attempts (the next model, one repair ask),
/// each with its own `AttemptPaid`. Counts, names and ids only: never the words a model was shown or wrote, so a test reads those from the fake's
/// `.recording()` and not from here.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CallEvent<'a> {
    /// The request is about to be paid for: every free refusal has passed.
    ModelStarted { request: usize },
    /// A paid attempt's row is settled. Fired by the task that paid, before the caller is handed the reply, so a caller dropped at its own `max_run` still
    /// sees every row booked.
    AttemptPaid { request: usize, model: Model, receipt: PaidRef },
    ModelAnswered { request: usize, answered_by: Model },
    ModelFailed { request: usize, trouble: Trouble },
    ToolStarted { name: &'a str, call_number: usize },
    ToolEnded { name: &'a str, call_number: usize, failed: bool },
    /// The model called a tool that does not exist or wrote arguments that do not fit its schema. The commonest failure of a run-time catalog: it costs a
    /// request and never reaches `execute`.
    ArgumentsRefused { name: &'a str, call_number: usize },
}

/// The observer a call carries, or nothing. Cloned into the paying task, which is why it is an `Arc`.
#[derive(Clone, Default)]
pub(crate) struct Watch {
    observer: Option<Arc<dyn Observer>>,
}

impl Watch {
    pub(crate) fn new(observer: Option<Arc<dyn Observer>>) -> Watch {
        Watch { observer }
    }

    /// Tells the observer, and survives it: a panic is logged and the call goes on.
    pub(crate) fn emit(&self, event: &CallEvent<'_>) {
        let Some(observer) = &self.observer else { return };
        if catch_unwind(AssertUnwindSafe(|| observer.observe(event))).is_err() {
            tracing::error!(name: "ai_client.observer_panicked", note = "the call went on and the paid reply was handed over");
        }
    }

    pub(crate) fn started(&self, request: usize) {
        self.emit(&CallEvent::ModelStarted { request });
    }

    pub(crate) fn answered(&self, request: usize, answered_by: Model) {
        self.emit(&CallEvent::ModelAnswered { request, answered_by });
    }

    pub(crate) fn failed(&self, request: usize, trouble: Trouble) {
        self.emit(&CallEvent::ModelFailed { request, trouble });
    }

    /// The request's ending, as the observer reads it.
    pub(crate) fn ended<T, R: Reasoned>(&self, request: usize, end: &Result<Answered<T>, Unanswered<R>>) {
        match end {
            Ok(answered) => self.answered(request, answered.answered_by),
            Err(unanswered) => self.failed(request, unanswered.reason.trouble()),
        }
    }
}
