//! A paid call's spans belong to the caller's span (design 7.3, "A call's task belongs to the caller's span").
//!
//! Every attempt runs in a task the client owns, and a task starts with no span entered. So whatever the task makes (budget's
//! `budget.pay`, the `ai_client.attempt` event) is a trace of its own unless the task is handed the caller's span when it
//! is spawned. These tests run each verb under a span the test opens, and read back, from a recorder that keeps every span's
//! parent, where the call's spans landed. They run on the scripted vendors (feature `fakes`): the network is replaced, the
//! task, the budget and the verbs are the real ones.

use std::future::{Future, IntoFuture};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError};
use std::task::Poll;
use std::time::Duration;

use ai_client::fakes::{Reply as Say, Script};
use ai_client::{AiClient, Check, Choices, Prompt, Transcriber, Transcript, MERCURY_2_5, UNIVERSAL_2};
use budget::Spend;
use budget::fakes::FakeLedger;
use bytes::Bytes;
use clock::{Clock, Time};
use http_body_util::Full;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id};
use tracing::{Event, Instrument as _, Subscriber};
use tracing_subscriber::layer::{Context, SubscriberExt};
use tracing_subscriber::registry::LookupSpan;
use tracing_subscriber::Layer;

#[derive(Serialize, JsonSchema)]
struct Question {
    text: String,
}

#[derive(Deserialize, JsonSchema)]
struct Reply {
    #[allow(dead_code, reason = "decoded to prove the scripted reply was read; the tests look at spans, not at the word")]
    word: String,
}

#[derive(Choices, Clone, Copy, Debug, PartialEq, Eq)]
enum Verdict {
    Keep,
    Drop,
}

static ASK: Prompt<Question, Reply> = Prompt::new("span-parent", "Say one word.", &[MERCURY_2_5], 100);

// `.measuring` so that Jev is really asked (one paid request, one `budget.pay`); the fixed answer behind it is free, so the
// only paid call in the test is the one under inspection.
static JUDGE: Check<Question, Verdict> = Check::otherwise_answer("span-parent-judge", "Keep it?", Verdict::Drop).measuring("2099-12-31", 3);

static HEAR: Transcriber = Transcriber::new(&[UNIVERSAL_2]);

fn question() -> Question {
    Question { text: "hello".to_owned() }
}

fn client(script: Script) -> (AiClient, Spend) {
    let (clock, _control) = Clock::manual(Time::UNIX_EPOCH);
    (AiClient::scripted(script, clock), FakeLedger::open().paying())
}

// ------------------------------------------------------------------------------------------------ the recorder

struct SpanSeen {
    name: &'static str,
    parent: Option<usize>,
    case: Option<String>,
}

struct EventSeen {
    name: &'static str,
    span: Option<usize>,
}

#[derive(Default)]
struct Seen {
    // A span's number is its place here, handed out at creation and never reused. The registry's own ids ARE reused once a
    // span closes, which would make a parent link read back as some later span.
    spans: Vec<SpanSeen>,
    events: Vec<EventSeen>,
    closed: Vec<usize>,
}

struct Serial(usize);

/// Only the field named `case` is read: it is how a test finds the span it opened.
struct Case(Option<String>);

impl Visit for Case {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "case" {
            self.0 = Some(value.to_owned());
        }
    }

    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

#[derive(Clone, Default)]
struct Recorder(Arc<Mutex<Seen>>);

impl Recorder {
    fn seen(&self) -> MutexGuard<'_, Seen> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl<S> Layer<S> for Recorder
where
    S: Subscriber + for<'a> LookupSpan<'a>,
{
    fn on_new_span(&self, attrs: &Attributes<'_>, id: &Id, ctx: Context<'_, S>) {
        let Some(span) = ctx.span(id) else { return };
        let parent = span.parent().and_then(|p| p.extensions().get::<Serial>().map(|s| s.0));
        let mut case = Case(None);
        attrs.record(&mut case);
        let mut seen = self.seen();
        let serial = seen.spans.len();
        seen.spans.push(SpanSeen { name: attrs.metadata().name(), parent, case: case.0 });
        span.extensions_mut().insert(Serial(serial));
    }

    fn on_event(&self, event: &Event<'_>, ctx: Context<'_, S>) {
        let span = ctx.event_span(event).and_then(|s| s.extensions().get::<Serial>().map(|x| x.0));
        self.seen().events.push(EventSeen { name: event.metadata().name(), span });
    }

    fn on_close(&self, id: Id, ctx: Context<'_, S>) {
        if let Some(serial) = ctx.span(&id).and_then(|s| s.extensions().get::<Serial>().map(|x| x.0)) {
            self.seen().closed.push(serial);
        }
    }
}

impl Seen {
    fn root_of(&self, case: &str) -> usize {
        let mut found = self.spans.iter().enumerate().filter(|(_, s)| s.case.as_deref() == Some(case)).map(|(i, _)| i);
        match (found.next(), found.next()) {
            (Some(root), None) => root,
            (None, _) => panic!("no span was opened for case {case:?}"),
            (Some(_), Some(_)) => panic!("case {case:?} names two spans: a test reused another's name"),
        }
    }

    fn is_under(&self, mut span: usize, root: usize) -> bool {
        while let Some(parent) = self.spans.get(span).and_then(|s| s.parent) {
            if parent == root {
                return true;
            }
            span = parent;
        }
        false
    }

    fn spans_under(&self, name: &str, root: usize) -> usize {
        self.spans.iter().enumerate().filter(|(i, s)| s.name == name && self.is_under(*i, root)).count()
    }

    fn spans_named(&self, name: &str) -> usize {
        self.spans.iter().filter(|s| s.name == name).count()
    }

    /// Spans of this name that start a trace of their own: the symptom.
    fn orphans(&self, name: &str) -> usize {
        self.spans.iter().filter(|s| s.name == name && s.parent.is_none()).count()
    }

    /// Events of this name made in the root span or anywhere below it.
    fn events_under(&self, name: &str, root: usize) -> usize {
        self.events.iter().filter(|e| e.name == name && e.span.is_some_and(|s| s == root || self.is_under(s, root))).count()
    }

    fn is_closed(&self, span: usize) -> bool {
        self.closed.contains(&span)
    }
}

/// One recorder for the whole test binary: a task may run on any worker thread, and only the global subscriber reaches all of them.
fn recorder() -> Recorder {
    static ONCE: OnceLock<Recorder> = OnceLock::new();
    ONCE.get_or_init(|| {
        let recorder = Recorder::default();
        if tracing::subscriber::set_global_default(tracing_subscriber::registry().with(recorder.clone())).is_err() {
            panic!("a subscriber was already installed in this test binary; the span tests need to be the only one");
        }
        recorder
    })
    .clone()
}

/// What every verb owes the caller's span, read after the call returned.
fn assert_call_is_under_the_caller(recorder: &Recorder, case: &str) {
    let seen = recorder.seen();
    let root = seen.root_of(case);
    let (orphans, all) = (seen.orphans("budget.pay"), seen.spans_named("budget.pay"));
    assert_eq!(orphans, 0, "{orphans} of {all} budget.pay spans started a trace of their own");
    assert_eq!(seen.spans_under("budget.pay", root), 1, "the call's budget.pay is not a descendant of the caller's span");
    assert_eq!(seen.events_under("ai_client.attempt", root), 1, "the call's ai_client.attempt event was not made inside the caller's span");
}

// ------------------------------------------------------------------------------------------------ the three verbs

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_json_calls_spans_are_under_the_callers() {
    let recorder = recorder();
    let (ai, spend) = client(Script::new().on(&ASK, [Say::answer(serde_json::json!({ "word": "hello" }))]));
    let caller = tracing::info_span!("caller", case = "json");
    let answered = ai.json(&ASK, &question(), &spend).into_future().instrument(caller).await;
    assert!(answered.is_ok(), "the scripted call did not answer");
    assert_call_is_under_the_caller(&recorder, "json");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_decide_calls_spans_are_under_the_callers() {
    let recorder = recorder();
    let (ai, spend) = client(Script::new().on(&JUDGE, [Say::pick(Verdict::Keep, 0.9)]));
    let caller = tracing::info_span!("caller", case = "decide");
    let answered = ai.decide(&JUDGE, &question(), &spend).into_future().instrument(caller).await;
    assert!(answered.is_ok(), "the scripted call did not answer");
    assert_call_is_under_the_caller(&recorder, "decide");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_transcribe_calls_spans_are_under_the_callers() {
    let recorder = recorder();
    let transcript = Transcript { text: "hello".to_owned(), language: None, segments: Vec::new(), audio_duration: None };
    let (ai, spend) = client(Script::new().on(&HEAR, [Say::heard(transcript)]));
    let caller = tracing::info_span!("caller", case = "transcribe");
    let audio = Full::new(Bytes::from_static(b"not really audio"));
    let heard = ai.transcribe(&HEAR, audio, Duration::from_secs(60), &spend).into_future().instrument(caller).await;
    assert!(heard.is_ok(), "the scripted call did not answer");
    assert_call_is_under_the_caller(&recorder, "transcribe");
}

// ------------------------------------------------------------------------------------------------ a caller that goes away

/// The task outlives a caller that is dropped (that is why it is a task of its own), and the span it carries is the caller's, so
/// the span is not closed until the paid call is over. The current-thread runtime makes the order certain: nothing runs between the
/// first poll that hands the call to its task and the drop.
#[tokio::test]
async fn a_caller_dropped_mid_call_keeps_its_span_open_until_the_paid_call_is_over() {
    let recorder = recorder();
    let (ai, spend) = client(Script::new().on(&ASK, [Say::answer(serde_json::json!({ "word": "hello" }))]));
    let caller = tracing::info_span!("caller", case = "dropped");
    let input = question();
    {
        let mut call = Box::pin(ai.json(&ASK, &input, &spend).into_future().instrument(caller));
        let waiting = std::future::poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await;
        assert!(matches!(waiting, Poll::Pending), "the call finished on its first poll, so nothing was handed to a task");
    }

    let root = recorder.seen().root_of("dropped");
    assert!(!recorder.seen().is_closed(root), "the caller's span closed with the dropped caller, while its paid call had not run");

    let mut waited = 0;
    while !recorder.seen().is_closed(root) {
        assert!(waited < 2_000, "the caller's span never closed: the paid call did not finish, or the span leaked");
        waited += 1;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let seen = recorder.seen();
    assert_eq!(seen.spans_under("budget.pay", root), 1, "the abandoned call's budget.pay is not a descendant of the caller's span");
    assert_eq!(seen.events_under("ai_client.attempt", root), 1, "the abandoned call's ai_client.attempt event was not made inside the caller's span");
    // Made only when the reply had nobody to go to, so this is the one event that exists for the dropped caller.
    assert_eq!(seen.events_under("ai_client.attempt_unclaimed", root), 1, "the abandoned call's ai_client.attempt_unclaimed event was not made inside the caller's span");
}

/// The price of that, for the spans ABOVE the caller: a span is not closed until every span made inside it is, so a dropped caller's
/// span holds its parent open, and that one its parent, up to the root of the trace. A trace exporter that sends a span when it
/// closes therefore sends none of them until the paid call is over, the root of the run included. Measured here with a root, a step
/// and a caller; with the span left out of the task (`tokio::spawn(task)`) all three close at the drop.
#[tokio::test]
async fn a_caller_dropped_mid_call_keeps_every_span_above_it_open_too() {
    let recorder = recorder();
    let (ai, spend) = client(Script::new().on(&ASK, [Say::answer(serde_json::json!({ "word": "hello" }))]));
    let root = tracing::info_span!("run", case = "ancestors-root");
    let step = tracing::info_span!(parent: &root, "step", case = "ancestors-step");
    let caller = tracing::info_span!(parent: &step, "caller", case = "ancestors-caller");
    let input = question();
    {
        let mut call = Box::pin(ai.json(&ASK, &input, &spend).into_future().instrument(caller));
        let waiting = std::future::poll_fn(|cx| Poll::Ready(call.as_mut().poll(cx))).await;
        assert!(matches!(waiting, Poll::Pending), "the call finished on its first poll, so nothing was handed to a task");
    }
    // The test lets go of its own handles too, so the only thing left holding any of the three open is the paid call's task.
    drop((root, step));

    let (root, step, caller) = {
        let seen = recorder.seen();
        (seen.root_of("ancestors-root"), seen.root_of("ancestors-step"), seen.root_of("ancestors-caller"))
    };
    assert!(recorder.seen().is_under(caller, root), "the test's own spans are not nested: the law below would prove nothing");
    for (name, span) in [("root", root), ("step", step), ("caller", caller)] {
        assert!(!recorder.seen().is_closed(span), "the {name} span closed with the dropped caller, while its paid call had not run");
    }

    let mut waited = 0;
    while !recorder.seen().is_closed(root) {
        assert!(waited < 2_000, "the root span never closed: the paid call did not finish, or the span leaked");
        waited += 1;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // Inside out: the caller's span closes first, and each one above it only when the one below it has.
    let seen = recorder.seen();
    let closed_at = |span: usize| seen.closed.iter().position(|closed| *closed == span);
    assert!(closed_at(caller) < closed_at(step) && closed_at(step) < closed_at(root), "the spans did not close from the inside out");
}
