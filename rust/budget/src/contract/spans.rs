//! A tiny thread-local `tracing` subscriber that records every span's name, parent and numeric
//! fields, and counts sqlx statements, so the suite can assert "the caller's span is an ancestor of
//! every budget span" (C21e), "one statement each" (C29) and "the wait columns name the row that
//! waited" (C39) without a dependency.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use crate::util::lock;

use tracing::field::{Field, Visit};
use tracing::span::{Attributes, Id, Record};
use tracing::{Event, Metadata, Subscriber};

#[derive(Default)]
struct Inner {
    names: HashMap<u64, &'static str>,
    metas: HashMap<u64, &'static Metadata<'static>>,
    parents: HashMap<u64, Option<u64>>,
    fields: HashMap<u64, HashMap<&'static str, f64>>,
    entered: Vec<u64>,
    statements: u64,
}

#[derive(Clone, Default)]
pub(super) struct SpanLog {
    inner: Arc<Mutex<Inner>>,
    next: Arc<AtomicU64>,
}

struct Numbers<'a>(&'a mut HashMap<&'static str, f64>);

impl Visit for Numbers<'_> {
    fn record_f64(&mut self, f: &Field, v: f64) {
        self.0.insert(f.name(), v);
    }
    fn record_u64(&mut self, f: &Field, v: u64) {
        self.0.insert(f.name(), v as f64);
    }
    fn record_i64(&mut self, f: &Field, v: i64) {
        self.0.insert(f.name(), v as f64);
    }
    fn record_debug(&mut self, _: &Field, _: &dyn std::fmt::Debug) {}
}

impl SpanLog {
    /// Installs this log as the default subscriber of the current thread until the guard drops.
    pub(super) fn install(&self) -> tracing::subscriber::DefaultGuard {
        let guard = tracing::subscriber::set_default(self.clone());
        // Another test thread may have hit a callsite first with no subscriber and cached "never".
        tracing::callsite::rebuild_interest_cache();
        guard
    }

    /// True when some span named `name` has an ancestor named `ancestor`.
    pub(super) fn has_descendant(&self, ancestor: &str, name: &str) -> bool {
        let g = lock(&self.inner);
        g.names.iter().filter(|(_, n)| **n == name).any(|(id, _)| {
            let mut cur = g.parents.get(id).copied().flatten();
            while let Some(p) = cur {
                if g.names.get(&p).copied() == Some(ancestor) {
                    return true;
                }
                cur = g.parents.get(&p).copied().flatten();
            }
            false
        })
    }

    /// The value of a numeric field of the most recent span named `name`.
    pub(super) fn field(&self, name: &str, field: &str) -> Option<f64> {
        let g = lock(&self.inner);
        let id = g
            .names
            .iter()
            .filter(|(_, n)| **n == name)
            .map(|(id, _)| *id)
            .max()?;
        g.fields.get(&id)?.get(field).copied()
    }

    /// How many sqlx statements ran since the log was installed.
    pub(super) fn statements(&self) -> u64 {
        lock(&self.inner).statements
    }

    pub(super) fn reset_statements(&self) {
        lock(&self.inner).statements = 0;
    }
}

impl Subscriber for SpanLog {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }

    fn new_span(&self, attrs: &Attributes<'_>) -> Id {
        let id = self.next.fetch_add(1, Ordering::SeqCst) + 1;
        let mut g = lock(&self.inner);
        g.names.insert(id, attrs.metadata().name());
        g.metas.insert(id, attrs.metadata());
        let parent = if attrs.is_root() {
            None
        } else if let Some(p) = attrs.parent() {
            Some(p.into_u64())
        } else if attrs.is_contextual() {
            g.entered.last().copied()
        } else {
            None
        };
        g.parents.insert(id, parent);
        let mut fields = HashMap::new();
        attrs.record(&mut Numbers(&mut fields));
        g.fields.insert(id, fields);
        Id::from_u64(id)
    }

    fn record(&self, id: &Id, values: &Record<'_>) {
        let mut g = lock(&self.inner);
        let fields = g.fields.entry(id.into_u64()).or_default();
        values.record(&mut Numbers(fields));
    }

    fn record_follows_from(&self, _: &Id, _: &Id) {}

    /// Without this, `Span::current()` is the empty span and a `record` on it is lost.
    fn current_span(&self) -> tracing_core::span::Current {
        let g = lock(&self.inner);
        match g
            .entered
            .last()
            .and_then(|id| g.metas.get(id).map(|m| (*id, *m)))
        {
            Some((id, meta)) => tracing_core::span::Current::new(Id::from_u64(id), meta),
            None => tracing_core::span::Current::none(),
        }
    }

    fn event(&self, e: &Event<'_>) {
        if e.metadata().target() == "sqlx::query" {
            lock(&self.inner).statements += 1;
        }
    }

    fn enter(&self, id: &Id) {
        lock(&self.inner).entered.push(id.into_u64());
    }

    fn exit(&self, id: &Id) {
        let mut g = lock(&self.inner);
        if let Some(pos) = g.entered.iter().rposition(|e| *e == id.into_u64()) {
            g.entered.remove(pos);
        }
    }
}
