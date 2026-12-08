//! What a call returns. Success never travels without its rows, and neither does a failure: both carry the
//! budget receipts of every request paid so far, in attempt order. Every job ends in the same two shapes, `Answered<T>`
//! and `Unanswered<R>`; only the reason type `R` is the job's own, because a call site names its job and an arm no call
//! can produce is a claim, not a design.

use std::fmt;

use budget::PaidRef;

use crate::models::Model;
use crate::seal::Reasoned;

/// `#[non_exhaustive]` blocks forging outside the crate; the fields are plain so a caller destructures with `..`
/// or writes `.answer`.
///
/// For `decide`, `answered_by` is Jev, the fallback's writer, or (for `Check::otherwise_answer`) the private row
/// Display `"fixed-answer"`. `receipts` holds Jev's row first when Jev was asked, and is EMPTY for a fixed answer
/// that asked no Jev. For a chat it holds every request's rows of THIS run: a resumed chat holds only this run's rows,
/// and the earlier runs' rows came back on their own `Answered`.
#[derive(Debug)]
#[must_use]
#[non_exhaustive]
pub struct Answered<T> {
    pub answer: T,
    pub answered_by: Model,
    pub receipts: Vec<PaidRef>,
}

/// How every call fails. NOT `std::error::Error`: `?` into anyhow does not compile, so "money ran out" cannot become
/// "failed" by accident. `receipts` are in attempt order, 0 or more (a decide: Jev's row, then the fallback's).
#[derive(Debug)]
#[must_use]
#[non_exhaustive]
pub struct Unanswered<R = Reason> {
    pub reason: R,
    pub receipts: Vec<PaidRef>,
}

impl<R> Unanswered<R> {
    pub(crate) fn new(reason: R, receipts: Vec<PaidRef>) -> Unanswered<R> {
        Unanswered { reason, receipts }
    }
}

impl<R> Answered<R> {
    pub(crate) fn new(answer: R, answered_by: Model, receipts: Vec<PaidRef>) -> Answered<R> {
        Answered { answer, answered_by, receipts }
    }
}

/// The reason types a job can end in: `Reason`, `EmbedReason`, `TranscribeReason`, `ChatReason`. Sealed, and with no
/// method of its own that a caller can see: what it says about an ending is read through `Unanswered`.
pub trait JobReason: Reasoned + fmt::Display + fmt::Debug {}

impl<R: JobReason> Unanswered<R> {
    /// Did this stop for money? True exactly for the endings that mean "finish this unit of work", never "failed" and
    /// never "retry": a loop over recordings finishes on a money stop and does not call it a failure.
    pub fn money_stopped(&self) -> bool {
        self.reason.money_stopped()
    }

    /// Whose trouble this ending is: a fact read off the reason, never what to do about it. It exists because a caller that
    /// matches a reason by hand decides for itself which endings are the input's fault and which are ours, and callers
    /// have decided the same ending in opposite ways (a reply cut at our own `max_tokens` is the clearest case).
    pub fn trouble(&self) -> Trouble {
        self.reason.trouble()
    }
}

/// A sentence for a person, from fixed words per arm: never a vendor's text, never the input, and never budget's own
/// text, whose ledger faults can carry a database's. A message and not a key: the wording may change, so nothing may
/// parse it or store it to compare later.
impl<R: JobReason> fmt::Display for Unanswered<R> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.reason, f)
    }
}

/// Whose trouble a failed call is: a fact read off the reason, never what to do about it.
/// Exhaustive on purpose, as every reason is: a new kind of trouble is a visible break for every caller that matches it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trouble {
    /// What was asked is what stopped the call: every model on the list declined it. ai-client knows that they said no, not why.
    TheInput,
    /// A size against a window or a cap, not a fact about the content: the prompt's input ceiling, a page's size limit or a chat's `largest_history`
    /// over the input, or the prompt's `max_tokens` that cut the reply. A different ceiling, or a model list with a bigger window, changes the outcome.
    /// `InputTooBig` carries no source, so a vendor's own refusal of the size, should an adapter report one, lands here too.
    OurLimit,
    /// The far side of the request gave nothing usable: throttled, hung, broke or dropped, or its reply could not be read, or was refused by
    /// the caller's own check after the one repair ask. ai-client cannot tell the vendor from the wire, nor a hung call from one that outran
    /// our own give-up bound, so all of it is here.
    TheModel,
    /// ai-client files it on our side of the wire (`OnOurSide`): a key, an account, a model that is gone, a shut window, a schema, an
    /// input type that cannot be written as JSON, a chat's own tool or table that broke, or a vendor's bare 400, which does not say why and so can
    /// also be a body over the model's real window.
    OurSetup,
    /// The budget said no, which is exactly what `Unanswered::money_stopped` names. A vendor's own empty account is `OurSetup`: it is an
    /// account we hold with them, and budget did not decide it.
    Money,
}

/// One cause on our side of the wire, as a fixed sentence: a key, an account, a window, a schema, a size the hold cannot
/// work out. Callers print it and cannot build one, which is the point: a caller that could push its own words through
/// ai-client's arm would turn a typed ending back into a string. No arms, because 0 of the callers branch on a cause (they
/// print it or drop it), and an arm nothing matches is a claim nobody checks (docs/lint/modules.md Rules 8 and 9).
///
/// Never input or vendor text: every sentence below is written here, once, and is the only way to make one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OurSide(&'static str);

impl fmt::Display for OurSide {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

impl OurSide {
    /// For the log line of an ending, where the sentence is a field and not a Display.
    pub(crate) const fn words(self) -> &'static str {
        self.0
    }

    pub(crate) const INPUT_CANNOT_BE_WRITTEN: OurSide = OurSide("the input could not be written as JSON");
    pub(crate) const REQUEST_UNWRITABLE: OurSide = OurSide("the request could not be written");
    pub(crate) const WINDOW_SHUT: OurSide = OurSide("calls to this vendor are paused after a refusal that a person must fix");
    pub(crate) const KEY_REFUSED: OurSide = OurSide("the key was refused");
    pub(crate) const NO_HTTP_CLIENT: OurSide = OurSide("the HTTP client could not be built");
    pub(crate) const NO_TRANSCRIPTION_KEY: OurSide = OurSide("no key was given for the vendor that transcribes");
    pub(crate) const NO_RATES: OurSide = OurSide("the model has no price on file");
    pub(crate) const HOLD_UNSIZED: OurSide = OurSide("the money to hold for this call could not be worked out");
    pub(crate) const ATTEMPT_LOST: OurSide = OurSide("the task carrying the request died");
    pub(crate) const SERVED_ANOTHER_MODEL: OurSide = OurSide("the vendor answered with another model than the one asked");
    pub(crate) const ACCOUNT_OUT: OurSide = OurSide("the account is out of credit");
    pub(crate) const MODEL_GONE: OurSide = OurSide("the model is gone from the vendor");
    pub(crate) const NO_ENDPOINT_FOR_REQUEST: OurSide = OurSide("no endpoint of the model takes a request of this shape");
    pub(crate) const REQUEST_REJECTED: OurSide = OurSide("the vendor rejected the request without saying why");
    pub(crate) const UNRECOGNISED_STATUS: OurSide = OurSide("the vendor answered with a status nobody has seen");
    pub(crate) const QUESTION_REJECTED: OurSide = OurSide("the vendor rejected the question");
    pub(crate) const THROTTLE_UNRECOGNISED: OurSide = OurSide("the vendor throttled in a way nobody has seen");
    pub(crate) const ACCESS_REFUSED: OurSide = OurSide("the vendor refused this key access to the job");
    pub(crate) const AUDIO_REJECTED: OurSide = OurSide("the vendor rejected the audio");
    pub(crate) const AUDIO_SOURCE_FAILED: OurSide = OurSide("the audio source failed while it was being sent");
    pub(crate) const AUDIO_NO_LENGTH: OurSide = OurSide("the audio body does not state its length");
    pub(crate) const AUDIO_EMPTY: OurSide = OurSide("the audio is empty");
    pub(crate) const NO_LENGTH_STATED: OurSide = OurSide("no longest audio was stated, so there is nothing to hold");
    pub(crate) const DUPLICATE_TOOL: OurSide = OurSide("two tools have the same name");
    pub(crate) const TOOL_REFUSED: OurSide = OurSide("a tool's schema, name or words cannot be sent to the vendor");
    pub(crate) const TOO_FEW_REQUESTS: OurSide = OurSide("a chat needs at least one request, and two when it has a tool, because the last request is sent with the tools barred");
    pub(crate) const HISTORY_UNUSABLE: OurSide = OurSide("the stored conversation is not one this prompt can carry on");
    pub(crate) const HISTORY_LIMIT_TOO_LARGE: OurSide = OurSide("the chat's largest history is over what the smallest listed model takes");
    pub(crate) const PAGE_EMPTY: OurSide = OurSide("the page is empty");
    pub(crate) const NO_TEXTS: OurSide = OurSide("no texts were given to embed");
    pub(crate) const EMPTY_TEXT: OurSide = OurSide("one of the texts to embed is empty");
    pub(crate) const NO_WRITER_KEY: OurSide = OurSide("no key was given for the vendor that writes and embeds");
    pub(crate) const NO_DECIDER_KEY: OurSide = OurSide("no key was given for the vendor that decides");
}

/// Exhaustive on purpose: a new arm is a visible break for every caller.
#[derive(Debug)]
pub enum Reason {
    OutOfMoney(budget::Exhausted),
    BudgetStopped(budget::Stopped),
    /// The input is over the size ai-client will send: the prompt's input ceiling, a policy ceiling checked free before any hold (it
    /// is not a proof that no model could take the input), or a vendor's refusal of the size, which can follow a paid ask.
    InputTooBig,
    /// Cut at `max_tokens` WITH a partial answer; it stops the list. A cut with EMPTY content is `Unreadable` and
    /// the next model is tried.
    AnswerTooBig,
    /// EVERY model asked declined: in the wrapper's `declined` arm or a typed vendor refusal field.
    Declined(Declined),
    /// A model replied and nothing decoded into the answer type, including an empty reply, or (for a call with `.validate`) what decoded was
    /// refused by the caller's check. Each model was asked once more with its reply and the error (a bounded repair, never blind); a
    /// caller must not retry on top. Fail closed.
    Unreadable,
    /// Throttled, hung, broke or dropped on every model. A fact about the world; each retry pays.
    RetryAfter,
    /// A fixed sentence, never input or vendor text: bad key (either vendor), empty account or quota,
    /// model gone, served another model, a schema bug, a hold that cannot be sized, a shut window.
    OnOurSide(OurSide),
}

/// Exhaustive on purpose. The arms of `Reason` that an embedding can really end in, and only those: no `Declined` (nothing is asked to be written, so
/// nothing is refused) and no `AnswerTooBig` (there is no output cap to hit). A job's arms may part from `Reason`'s, so each job has its own type.
#[derive(Debug)]
pub enum EmbedReason {
    OutOfMoney(budget::Exhausted),
    BudgetStopped(budget::Stopped),
    /// More texts than one call takes (2,048), or a text over the model's longest. Free, before any hold; or the vendor's refusal of the size.
    InputTooBig,
    /// A reply that is not one vector per text of one width, or has the wrong count. Fail closed; never retry on top.
    Unreadable,
    /// Throttled, hung, broke or dropped. A fact about the world; each retry pays.
    RetryAfter,
    /// A fixed sentence: no texts, an empty text, bad key, empty account, model gone, served another model, a hold that cannot be
    /// sized, a shut window.
    OnOurSide(OurSide),
}

/// Exhaustive on purpose. The arms of `Reason` that a transcription can really end in, and only those: no `Declined`
/// (no schema of ours, so no refusal) and no `AnswerTooBig` (no output cap). An arm no call can produce is a claim,
/// not a design, and would make every caller write a match arm that never runs.
#[derive(Debug)]
pub enum TranscribeReason {
    OutOfMoney(budget::Exhausted),
    BudgetStopped(budget::Stopped),
    /// A body over the smallest `max_bytes` in the list (2.2 GB). Free, before any hold.
    InputTooBig,
    /// An empty transcript, a garbled reply or a job the vendor ended as `error`. Hold the file out; never retry on
    /// top. Fail closed.
    Unreadable,
    /// Hung, broke, dropped, 408, 429 or 5xx. A fact about the world; each retry pays.
    RetryAfter,
    /// A fixed sentence: no key, bad key, a body with no length, an empty body, a shut window, served another model, a hold that
    /// cannot be sized, the caller's own body failed.
    OnOurSide(OurSide),
}

// `Reasoned` is written out for each reason type with a match that has no catch-all, so a new arm cannot compile until it says whose trouble it is. (A macro would write
// the three from one table, but a `macro_rules!` is a counted exception in ci/macro-ratchet.toml that only the founder raises.)

impl Reasoned for Reason {
    fn trouble(&self) -> Trouble {
        match self {
            Reason::OutOfMoney(_) | Reason::BudgetStopped(_) => Trouble::Money,
            Reason::Declined(_) => Trouble::TheInput,
            Reason::InputTooBig | Reason::AnswerTooBig => Trouble::OurLimit,
            Reason::Unreadable | Reason::RetryAfter => Trouble::TheModel,
            Reason::OnOurSide(_) => Trouble::OurSetup,
        }
    }
}

impl Reasoned for EmbedReason {
    fn trouble(&self) -> Trouble {
        match self {
            EmbedReason::OutOfMoney(_) | EmbedReason::BudgetStopped(_) => Trouble::Money,
            EmbedReason::InputTooBig => Trouble::OurLimit,
            EmbedReason::Unreadable | EmbedReason::RetryAfter => Trouble::TheModel,
            EmbedReason::OnOurSide(_) => Trouble::OurSetup,
        }
    }
}

impl Reasoned for TranscribeReason {
    fn trouble(&self) -> Trouble {
        match self {
            TranscribeReason::OutOfMoney(_) | TranscribeReason::BudgetStopped(_) => Trouble::Money,
            TranscribeReason::InputTooBig => Trouble::OurLimit,
            TranscribeReason::Unreadable | TranscribeReason::RetryAfter => Trouble::TheModel,
            TranscribeReason::OnOurSide(_) => Trouble::OurSetup,
        }
    }
}

impl JobReason for Reason {}
impl JobReason for EmbedReason {}
impl JobReason for TranscribeReason {}

/// Display `"declined by <m1>, <m2>"`, and that Display IS the text memo stores as the row's `answered_by` for a
/// kept refusal: every model on the list refused, so no one model is the answerer. No public constructor, so an
/// outage cannot be stored as "the models would not answer". Model explanations are separate, untrusted text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declined {
    by: Vec<(Model, Option<String>)>,
}

impl Declined {
    pub(crate) fn new(by: Vec<(Model, Option<String>)>) -> Declined {
        Declined { by }
    }

    /// Each declining model and its explanation, in attempt order. An explanation is untrusted model text,
    /// not a diagnosis or a policy decision. `None` means the refusal carried no explanation.
    /// Display deliberately omits these words; callers choose where to retain or show them.
    pub fn explanations(&self) -> impl Iterator<Item = (Model, Option<&str>)> {
        self.by.iter().map(|(model, explanation)| (*model, explanation.as_deref()))
    }
}

impl fmt::Display for Declined {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("declined by ")?;
        for (i, (model, _)) in self.by.iter().enumerate() {
            if i > 0 {
                f.write_str(", ")?;
            }
            write!(f, "{model}")?;
        }
        Ok(())
    }
}

impl fmt::Display for Reason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Reason::OutOfMoney(_) => f.write_str("out of money"),
            Reason::BudgetStopped(_) => f.write_str("stopped by the budget"),
            Reason::InputTooBig => f.write_str("input too big for every model on the list"),
            Reason::AnswerTooBig => f.write_str("answer cut at the token cap"),
            Reason::Declined(declined) => fmt::Display::fmt(declined, f),
            Reason::Unreadable => f.write_str("no model's reply could be read"),
            Reason::RetryAfter => f.write_str("every model was throttled, hung, broke or dropped; asking again may work"),
            Reason::OnOurSide(why) => write!(f, "on our side: {why}"),
        }
    }
}

impl fmt::Display for EmbedReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EmbedReason::OutOfMoney(_) => f.write_str("out of money"),
            EmbedReason::BudgetStopped(_) => f.write_str("stopped by the budget"),
            EmbedReason::InputTooBig => f.write_str("input too big for the embedding model"),
            EmbedReason::Unreadable => f.write_str("the reply was not one vector per text"),
            EmbedReason::RetryAfter => f.write_str("throttled, hung, broke or dropped; asking again may work"),
            EmbedReason::OnOurSide(why) => write!(f, "on our side: {why}"),
        }
    }
}

impl fmt::Display for TranscribeReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TranscribeReason::OutOfMoney(_) => f.write_str("out of money"),
            TranscribeReason::BudgetStopped(_) => f.write_str("stopped by the budget"),
            TranscribeReason::InputTooBig => f.write_str("audio too big for the transcription models"),
            TranscribeReason::Unreadable => f.write_str("the transcript was empty or could not be read"),
            TranscribeReason::RetryAfter => f.write_str("throttled, hung, broke or dropped; asking again may work"),
            TranscribeReason::OnOurSide(why) => write!(f, "on our side: {why}"),
        }
    }
}
