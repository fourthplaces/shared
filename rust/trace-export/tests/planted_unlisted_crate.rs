//! A PLANTED RED for the reach law: the exporter is told about `alpha` and not `beta`, which is how a new organ's spans go missing when
//! nobody adds its crate to the list. The same world and the same check as `reach_law.rs` must report exactly what never left.
#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests assert by panicking")]
mod kit;

use std::collections::BTreeMap;

use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

#[test]
fn a_crate_missing_from_the_list_is_reported_span_by_span() {
    let (exporter, collected) = trace_export::testkit::in_memory(kit::EXPORTED.iter().copied().take(1));
    tracing_subscriber::registry().with(exporter.layer()).init();

    kit::run();

    let seen = collected.spans().unwrap();
    let names: Vec<&str> = seen.iter().map(|s| s.name.as_str()).collect();
    let verdict = kit::Verdict::of(&names);
    assert_eq!(verdict.missing, BTreeMap::from([("beta.fetch", 24), ("beta.page", 24)]));
    assert!(verdict.left_home.is_empty());
    drop(exporter);
}
