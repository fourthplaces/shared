//! A small busy world shared by the reach laws: the traffic a real process has and a bare test does not. Four worker threads, spans made
//! in nested modules of two exported crates, spans of crates that must stay home, bridged `log` records between them, and an error
//! event carrying a URL.
//!
//! Spans are made with an explicit `target:` so one test file can pose as several crates.

use std::collections::BTreeMap;

use tracing::{debug_span, error, info_span, trace_span, Instrument};

/// The crates the world's exporter is told about.
pub(crate) const EXPORTED: &[&str] = &["alpha", "beta"];

/// A span the world makes under an exported crate: its name and how many times.
const MADE_UNDER_EXPORTED: &[(&str, usize)] = &[
    ("alpha.round", 1),
    ("alpha.recall", 1),
    ("alpha.search", 1),
    ("alpha.capture", 1),
    ("alpha.extract", 1),
    ("alpha.admit", 1),
    ("alpha.frontier", 1),
    ("beta.page", PAGES),
    ("beta.fetch", PAGES),
];

/// Spans that must never leave: another crate, a crate whose name only starts like an exported one, and a level finer than DEBUG.
const MADE_ELSEWHERE: &[&str] = &["gamma.query", "alphabet.other", "alpha.too_fine"];

const PAGES: usize = 24;
const SECRET: &str = "http://user:token@internal.example/path";

/// Runs the world on four worker threads and returns when every span has closed.
pub(crate) fn run() {
    let runtime = tokio::runtime::Builder::new_multi_thread().worker_threads(4).build().unwrap_or_else(|e| panic!("runtime: {e}"));
    runtime.block_on(round());
}

async fn round() {
    let round = debug_span!(target: "alpha", parent: None, "alpha.round");
    // The seven phases, each from a different module depth and level, as a real round's are.
    let phases = [
        info_span!(target: "alpha", parent: &round, "alpha.recall"),
        debug_span!(target: "alpha::deep", parent: &round, "alpha.search"),
        info_span!(target: "alpha::deep::deeper", parent: &round, "alpha.capture"),
        debug_span!(target: "alpha", parent: &round, "alpha.extract"),
        info_span!(target: "alpha::deep", parent: &round, "alpha.admit"),
        debug_span!(target: "alpha::deep::deeper", parent: &round, "alpha.frontier"),
    ];
    let capture = phases[2].clone();
    let mut tasks = Vec::new();
    for page in 0..PAGES {
        let phase = capture.clone();
        tasks.push(tokio::spawn(async move {
            // A bridged `log` record right before the span: what hyper and sqlx send in a real process.
            log::debug!(target: "hyper::proto", "noise before page {page}");
            let fetch = info_span!(target: "beta::net", parent: &phase, "beta.fetch");
            async {
                tokio::task::yield_now().await;
                log::debug!(target: "reqwest::connect", "noise inside the fetch");
                // An exported span under a span that stays home: the parent chain must jump over it.
                let query = info_span!(target: "gamma", "gamma.query", statement = "SELECT secret FROM t");
                async {
                    let page = debug_span!(target: "beta", "beta.page", page);
                    page.in_scope(|| error!(target: "beta", error = SECRET, "the fetch failed"));
                    tokio::task::yield_now().await;
                }
                .instrument(query)
                .await;
            }
            .instrument(fetch)
            .await;
        }));
    }
    for task in tasks {
        task.await.unwrap_or_else(|e| panic!("task: {e}"));
    }
    drop(info_span!(target: "alphabet", "alphabet.other"));
    drop(trace_span!(target: "alpha", "alpha.too_fine"));
    // The phase spans close in the order a round closes them, last.
    drop(capture);
    drop(phases);
    drop(round);
}

/// What a collector received of the world, by span name.
pub(crate) struct Verdict {
    /// Spans made under an exported crate that never arrived, with how many.
    pub(crate) missing: BTreeMap<&'static str, usize>,
    /// Spans that must stay home and left anyway.
    pub(crate) left_home: Vec<&'static str>,
}

impl Verdict {
    pub(crate) fn of(arrived: &[&str]) -> Self {
        let missing = MADE_UNDER_EXPORTED
            .iter()
            .filter_map(|(name, made)| {
                let got = arrived.iter().filter(|a| *a == name).count();
                (got < *made).then_some((*name, made - got))
            })
            .collect();
        let left_home = MADE_ELSEWHERE.iter().copied().filter(|name| arrived.contains(name)).collect();
        Self { missing, left_home }
    }
}
