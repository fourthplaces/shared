//! THE LAW: every span a crate in the exporter's list makes arrives at the collector, the spans of every other crate and every event
//! stay home. The process is the production shape: the exporter beside a per-layer-filtered stderr layer, the `log` bridge installed,
//! four worker threads.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests assert by panicking")]
mod kit;

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;
use tracing_subscriber::Layer;

#[test]
fn every_span_of_an_exported_crate_arrives_and_nothing_else_does() {
    let (exporter, collected) = trace_export::testkit::in_memory(kit::EXPORTED.iter().copied());
    tracing_subscriber::registry()
        .with(exporter.layer())
        .with(tracing_subscriber::fmt::layer().with_writer(std::io::sink).with_filter(tracing_subscriber::EnvFilter::new("warn")))
        .init();

    kit::run();

    let seen = collected.spans().unwrap();
    let names: Vec<&str> = seen.iter().map(|s| s.name.as_str()).collect();
    let verdict = kit::Verdict::of(&names);
    assert!(verdict.missing.is_empty(), "created but never delivered: {:?}", verdict.missing);
    assert!(verdict.left_home.is_empty(), "left the process: {:?}", verdict.left_home);
    for s in &seen {
        assert_eq!(s.events, 0, "'{}' exported an event", s.name);
        for (k, v) in &s.attributes {
            assert!(!v.contains("token@") && !v.contains("SELECT"), "'{}' leaked text through '{k}': {v}", s.name);
        }
    }
    // A page sits under a span that stayed home; its parent must be the nearest span that left.
    let by_id: std::collections::HashMap<u64, &trace_export::testkit::Seen> = seen.iter().map(|s| (s.id, s)).collect();
    for page in seen.iter().filter(|s| s.name == "beta.page") {
        let parent = page.parent.and_then(|p| by_id.get(&p)).map(|p| p.name.as_str());
        assert_eq!(parent, Some("beta.fetch"), "a page's parent");
    }
    drop(exporter);
}
