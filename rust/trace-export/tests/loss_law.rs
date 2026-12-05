//! `finish` says what the run lost. Each law drives the real exporter to a real socket on this machine.
//!
//! The first three failed against the exporter as it was: `finish` returned `Ok(())` after a dead collector, after a queue that dropped
//! 7,000 spans, and after `OTEL_TRACES_SAMPLER=always_off` left the run with nothing to send.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests assert by panicking")]

mod collector;

use std::process::Command;
use std::time::Duration;

use collector::Collector;
use trace_export::Exporter;
use tracing::info_span;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::Registry;

fn make_spans(exporter: &Exporter, how_many: usize) {
    let subscriber = Registry::default().with(exporter.layer());
    tracing::subscriber::with_default(subscriber, || {
        for n in 0..how_many {
            drop(info_span!(target: "law", "law.thing", attr = n));
        }
    });
}

/// A collector that is down at `finish` time: the address was fine at start, nothing answers now.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_collector_is_reported_not_swallowed() {
    let exporter = Exporter::start("law", Some("http://127.0.0.1:9"), ["law"]).unwrap();
    make_spans(&exporter, 5);
    let lost = tokio::task::spawn_blocking(move || exporter.finish()).await.unwrap().unwrap_err();
    assert_eq!((lost.ended, lost.delivered), (5, 0), "{lost}");
    assert_eq!(lost.cause.export_failed, 5, "the collector was asked and did not take them: {lost}");
    assert_eq!(lost.cause.never_sent, 0, "{lost}");
    assert!(lost.to_string().contains("5 of 5"), "{lost}");
}

/// The batch queue holds 2,048; the worker is stuck in the first export; the rest of a 10,000-span burst is dropped by the SDK without a word.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn spans_past_the_queue_are_counted_in_the_result() {
    let collector = Collector::start(Duration::from_millis(1500));
    let exporter = Exporter::start("law", Some(&collector.url()), ["law"]).unwrap();
    make_spans(&exporter, 10_000);
    let lost = tokio::task::spawn_blocking(move || exporter.finish()).await.unwrap().unwrap_err();
    assert_eq!(lost.ended, 10_000, "{lost}");
    assert_eq!(lost.delivered + lost.cause.export_failed + lost.cause.never_sent, 10_000, "every span is accounted for: {lost}");
    assert_eq!(lost.cause.export_failed, 0, "the collector took every batch it was sent: {lost}");
    // One batch in flight and 2,048 in the queue can be delivered; the rest of the burst never got that far.
    assert!(lost.cause.never_sent >= 7_000, "{lost}");
    assert!(lost.cause.shutdown.is_none(), "{lost}");
}

/// The shell of an earlier experiment must not decide what this run measures. The same test runs twice: here, and in a child process
/// whose environment would blind the SDK's defaults (a sampler that keeps nothing, and a limit of zero attributes).
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_environment_cannot_switch_measurement_off() {
    let collector = Collector::start(Duration::ZERO);
    let exporter = Exporter::start("law", Some(&collector.url()), ["law"]).unwrap();
    make_spans(&exporter, 1000);
    tokio::task::spawn_blocking(move || exporter.finish()).await.unwrap().unwrap();
    assert_eq!(collector.count("law.thing"), 1000, "every span arrived");
    assert!(collector.count("attr") >= 1000, "and kept its attribute");
}

#[test]
fn the_same_holds_with_a_blinding_environment() {
    let exe = std::env::current_exe().unwrap();
    let out = Command::new(exe)
        .args(["--exact", "the_environment_cannot_switch_measurement_off", "--nocapture"])
        .env("OTEL_TRACES_SAMPLER", "always_off")
        .env("OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT", "0")
        .output()
        .unwrap();
    assert!(out.status.success(), "{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
}
