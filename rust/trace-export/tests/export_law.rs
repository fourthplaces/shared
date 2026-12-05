//! What leaves, and when nothing does: driven through the real exporter to a real socket on this machine.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests assert by panicking")]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use trace_export::{Exporter, StartFailed};
use tracing::info_span;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::Registry;

/// Off by default: with no collector named there is no layer, no exporter thread and no socket, which is what keeps a plain run
/// unchanged.
#[test]
fn no_collector_means_no_layer_and_nothing_to_flush() {
    for off in [None, Some(""), Some("   ")] {
        let exporter = Exporter::start("law", off, ["law"]).unwrap();
        assert!(exporter.layer::<Registry>().is_none(), "{off:?} is no collector");
        exporter.finish().unwrap();
    }
}

#[test]
fn a_collector_address_that_cannot_work_stops_the_start() {
    assert!(matches!(Exporter::start("law", Some("https://collector:4318"), ["law"]), Err(StartFailed::NotPlainHttp(_))));
    assert!(matches!(Exporter::start("law", Some("http://collector:4318/v1/traces"), ["law"]), Err(StartFailed::HasPath(_))));
}

/// `finish` is what delivers the last batch: the batch tick is seconds away, and the scout leaves through `std::process::exit`.
/// Started inside a runtime, as a `#[tokio::main]` binary starts it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn finish_delivers_the_last_spans_to_the_traces_path() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let collector = std::thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        let mut got = Vec::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = stream.read(&mut buf).unwrap();
            got.extend_from_slice(buf.get(..n).unwrap());
            let text = String::from_utf8_lossy(&got).to_lowercase();
            let Some(head_end) = text.find("\r\n\r\n") else { continue };
            let length: usize =
                text.lines().find_map(|l| l.strip_prefix("content-length:")).map_or(0, |v| v.trim().parse().unwrap());
            if got.len() >= head_end + 4 + length {
                break;
            }
        }
        stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n").unwrap();
        got
    });

    let exporter = Exporter::start("law", Some(&format!("http://{address}")), ["law"]).unwrap();
    let subscriber = Registry::default().with(exporter.layer());
    tracing::subscriber::with_default(subscriber, || drop(info_span!(target: "law", "law.thing")));
    tokio::task::spawn_blocking(move || exporter.finish()).await.unwrap().unwrap();

    let request = collector.join().unwrap();
    let text = String::from_utf8_lossy(&request);
    assert!(text.starts_with("POST /v1/traces HTTP/1.1"), "{}", text.lines().next().unwrap_or(""));
    assert!(text.to_lowercase().contains("content-type: application/x-protobuf"));
    assert!(text.contains("law.thing"), "the span's name is in the body");
}

/// A collector that is down must never hold a finished run open or panic the process.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_collector_does_not_hold_the_run_open() {
    let exporter = Exporter::start("law", Some("http://127.0.0.1:9"), ["law"]).unwrap();
    let subscriber = Registry::default().with(exporter.layer());
    tracing::subscriber::with_default(subscriber, || drop(info_span!(target: "law", "law.thing")));
    let finished = tokio::time::timeout(Duration::from_secs(20), tokio::task::spawn_blocking(move || exporter.finish())).await;
    assert!(finished.is_ok(), "finish did not return");
}
