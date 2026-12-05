//! A PLANTED RED for the reach law, shaped like the loss measured on the speed branch's real round: a round span arrives with most of
//! its phases missing. The layer here matches a crate's target exactly instead of "the crate or beneath it", so every span made in a
//! sub-module is created and never delivered. Nothing errors; only the count shows it.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests assert by panicking")]
mod kit;

use std::collections::BTreeMap;

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_sdk::trace::{InMemorySpanExporter, SdkTracerProvider};
use tracing_subscriber::filter::filter_fn;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

#[test]
fn a_filter_that_loses_submodule_spans_is_reported_span_by_span() {
    let memory = InMemorySpanExporter::default();
    let provider = SdkTracerProvider::builder().with_simple_exporter(memory.clone()).build();
    let lossy = tracing_opentelemetry::layer()
        .with_tracer(provider.tracer("planted"))
        .with_filter(filter_fn(|m| m.is_span() && *m.level() <= tracing::Level::DEBUG && kit::EXPORTED.contains(&m.target())));
    tracing_subscriber::registry().with(lossy).init();

    kit::run();

    let finished = memory.get_finished_spans().unwrap();
    let names: Vec<&str> = finished.iter().map(|s| s.name.as_ref()).collect();
    let verdict = kit::Verdict::of(&names);
    assert_eq!(verdict.missing, BTreeMap::from([("alpha.admit", 1), ("alpha.capture", 1), ("alpha.frontier", 1), ("alpha.search", 1), ("beta.fetch", 24)]));
    assert!(verdict.left_home.is_empty());
}
