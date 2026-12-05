//! Which spans may leave: spans only, of the crates the caller names, at DEBUG or coarser.

use std::sync::Arc;

use tracing::subscriber::Interest;
use tracing::{Level, Metadata};
use tracing_subscriber::filter::LevelFilter;
use tracing_subscriber::layer::{Context, Filter};

/// SPANS only. The OTel layer turns every event into a span event with all its fields and exports error values as text, so an event
/// (and with it an error string, a URL or a page's words) must never reach it. Other crates' spans are out too: a library picks its
/// own fields and nothing says they are typed, while the organs' own spans carry numbers and names by the organs' own rule.
///
/// Not `filter_fn`, on purpose. On the speed branch's real search round (tracing-opentelemetry 0.32), a `filter_fn` layer lost the
/// `round` span and 5 of the 7 `phase.*` spans, created and never delivered to it or to a sibling `fmt` layer, while the other two
/// phases arrived; answering `Interest::sometimes` made the loss go away. The cause was never found, and no small rebuild of that
/// round loses a span (4 threads, bridged `log` noise, a sibling `fmt` layer at three levels, both layer orders). So the fix is kept
/// as measured, at the price of one `enabled` call per exported span, and the laws in `tests/` check the symptom, a created span that
/// never arrives; they cannot tell `sometimes` from `always`.
pub(crate) struct OurSpans(pub(crate) Arc<[&'static str]>);

impl OurSpans {
    fn wants(&self, m: &Metadata<'_>) -> bool {
        m.is_span() && *m.level() <= Level::DEBUG && self.0.iter().any(|krate| in_crate(m.target(), krate))
    }
}

/// `target` is `module_path!()` unless a macro overrides it, so a crate's spans sit at its name or beneath it. `archive` must not
/// match `archive_tools`.
fn in_crate(target: &str, krate: &str) -> bool {
    target.strip_prefix(krate).is_some_and(|rest| rest.is_empty() || rest.starts_with("::"))
}

impl<S> Filter<S> for OurSpans {
    fn enabled(&self, m: &Metadata<'_>, _: &Context<'_, S>) -> bool {
        self.wants(m)
    }

    fn callsite_enabled(&self, m: &'static Metadata<'static>) -> Interest {
        if self.wants(m) {
            Interest::sometimes()
        } else {
            Interest::never()
        }
    }

    // Without a hint a filtered layer reports none, and the registry then raises the process-wide maximum level to TRACE.
    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::DEBUG)
    }
}

#[cfg(test)]
mod tests {
    use super::in_crate;

    #[test]
    fn a_crate_is_its_name_or_beneath_it_never_a_longer_name() {
        assert!(in_crate("archive", "archive"));
        assert!(in_crate("archive::span", "archive"));
        assert!(!in_crate("archive_tools::span", "archive"));
        assert!(!in_crate("sqlx::query", "archive"));
        assert!(!in_crate("", "archive"));
    }
}
