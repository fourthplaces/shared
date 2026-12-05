//! Two counters around the SDK's batch pipeline, so a run can say how many spans it made and how many a collector took.
//!
//! The SDK drops a span in two places without telling the caller: a full batch queue (2,048 waiting; its own dropped counter is
//! private and only logged once to stderr) and a batch the collector refuses after the SDK's retries. `ended` is counted when a span
//! closes, `delivered` when the collector acknowledged the batch that held it, so `ended - delivered` is every span the run lost,
//! whatever the cause, and `refused` separates a collector that said no from a queue that never got the span as far as the wire.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use opentelemetry::Context;
use opentelemetry_sdk::error::OTelSdkResult;
use opentelemetry_sdk::trace::{Span, SpanData, SpanExporter, SpanProcessor};
use opentelemetry_sdk::Resource;

#[derive(Debug, Default)]
pub(crate) struct Tally {
    ended: AtomicU64,
    delivered: AtomicU64,
    refused: AtomicU64,
}

/// What the counters read, once shutdown has returned.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Counts {
    pub(crate) ended: u64,
    pub(crate) delivered: u64,
    pub(crate) refused: u64,
}

impl Tally {
    pub(crate) fn read(&self) -> Counts {
        Counts {
            ended: self.ended.load(Ordering::SeqCst),
            delivered: self.delivered.load(Ordering::SeqCst),
            refused: self.refused.load(Ordering::SeqCst),
        }
    }
}

/// Counts a span when it closes. It is added beside the batch processor, not around it: every processor sees every ended span.
#[derive(Debug)]
pub(crate) struct Ended(pub(crate) Arc<Tally>);

impl SpanProcessor for Ended {
    fn on_start(&self, _: &mut Span, _: &Context) {}

    fn on_end(&self, _: SpanData) {
        self.0.ended.fetch_add(1, Ordering::SeqCst);
    }

    fn force_flush(&self) -> OTelSdkResult {
        Ok(())
    }

    fn shutdown_with_timeout(&self, _: Duration) -> OTelSdkResult {
        Ok(())
    }

    fn set_resource(&mut self, _: &Resource) {}
}

/// Counts the spans of every batch by what the collector answered, and passes everything else through.
#[derive(Debug)]
pub(crate) struct Delivered<E> {
    pub(crate) inner: E,
    pub(crate) tally: Arc<Tally>,
}

impl<E: SpanExporter> SpanExporter for Delivered<E> {
    fn export(&self, batch: Vec<SpanData>) -> impl Future<Output = OTelSdkResult> + Send {
        let spans = batch.len() as u64;
        let sending = self.inner.export(batch);
        let tally = Arc::clone(&self.tally);
        async move {
            let answer = sending.await;
            let counter = if answer.is_ok() { &tally.delivered } else { &tally.refused };
            counter.fetch_add(spans, Ordering::SeqCst);
            answer
        }
    }

    fn shutdown_with_timeout(&self, timeout: Duration) -> OTelSdkResult {
        self.inner.shutdown_with_timeout(timeout)
    }

    fn force_flush(&self) -> OTelSdkResult {
        self.inner.force_flush()
    }

    fn set_resource(&mut self, resource: &Resource) {
        self.inner.set_resource(resource);
    }
}
