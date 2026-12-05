//! An exporter that keeps what would have left, so a law can read it back. The spans pass through the same layer, filter and attribute
//! rules as a real export; only the socket is replaced. Built for laws in other crates, which should not have to name the
//! OpenTelemetry types to ask "did my span arrive".

use std::collections::BTreeMap;

use std::sync::Arc;

use opentelemetry_sdk::trace::InMemorySpanExporter;

use crate::count::{Delivered, Tally};
use crate::{measuring, Exporter};

/// What the in-memory collector holds.
#[derive(Clone)]
pub struct Collected(InMemorySpanExporter);

/// One exported span, as a collector would receive it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Seen {
    pub name: String,
    pub id: u64,
    /// The exporting ancestor, if any. A parent that was not exported is not named: the nearest exported ancestor stands in.
    pub parent: Option<u64>,
    pub trace: u128,
    /// Every attribute, written as text.
    pub attributes: BTreeMap<String, String>,
    pub events: usize,
}

#[derive(Debug, thiserror::Error)]
#[error("the in-memory collector could not be read: {0}")]
pub struct ReadFailed(String);

/// An exporter whose spans are kept in memory. Each span is handed over the moment it closes, so a law reads no timer.
pub fn in_memory(crates: impl IntoIterator<Item = &'static str>) -> (Exporter, Collected) {
    let memory = InMemorySpanExporter::default();
    // The same builder as a real export, so a law over the in-memory collector also sees the pinned sampler and limits and the same counts.
    let tally = Arc::new(Tally::default());
    let provider = measuring(Arc::clone(&tally)).with_simple_exporter(Delivered { inner: memory.clone(), tally: Arc::clone(&tally) }).build();
    (Exporter { provider: Some(provider), crates: crates.into_iter().collect(), tally }, Collected(memory))
}

impl Collected {
    /// Every span that has closed, in the order the collector received them.
    pub fn spans(&self) -> Result<Vec<Seen>, ReadFailed> {
        let finished = self.0.get_finished_spans().map_err(|e| ReadFailed(e.to_string()))?;
        Ok(finished
            .iter()
            .map(|s| Seen {
                name: s.name.to_string(),
                id: u64::from_be_bytes(s.span_context.span_id().to_bytes()),
                parent: Some(u64::from_be_bytes(s.parent_span_id.to_bytes())).filter(|p| *p != 0),
                trace: u128::from_be_bytes(s.span_context.trace_id().to_bytes()),
                attributes: s.attributes.iter().map(|kv| (kv.key.to_string(), kv.value.as_str().into_owned())).collect(),
                events: s.events.len(),
            })
            .collect())
    }
}
