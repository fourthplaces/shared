//! How spans leave the process. Timing only: nothing here reads a span back, and only the spans of the crates the caller names are
//! admitted, never an event, so no error text, URL or page text can be exported.
//!
//! Off unless a collector address is given: with `None` there is no exporter, no thread, no socket and no layer.
//!
//! ```
//! use tracing_subscriber::layer::SubscriberExt;
//!
//! // A binary passes its collector address (a flag, or OTEL_EXPORTER_OTLP_ENDPOINT through clap); `None` is off and starts nothing.
//! let exporter = trace_export::Exporter::start("scout", None, ["archive", "budget", "scout"])?;
//! let subscriber = tracing_subscriber::registry().with(exporter.layer());
//! tracing::subscriber::with_default(subscriber, || { /* the run */ });
//! // Before `std::process::exit`, which skips Drop while the last batch is still waiting for its tick.
//! exporter.finish()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

mod count;
mod filter;
#[cfg(feature = "testkit")]
pub mod testkit;

use std::sync::Arc;
use std::time::Duration;

use opentelemetry::trace::TracerProvider as _;
use opentelemetry_otlp::WithExportConfig as _;
use opentelemetry_sdk::trace::{Sampler, SdkTracerProvider, SpanLimits, TracerProviderBuilder};
use opentelemetry_sdk::Resource;
use tracing::Subscriber;
use tracing_subscriber::layer::Layer;
use tracing_subscriber::registry::LookupSpan;

use crate::count::{Delivered, Ended, Tally};
use crate::filter::OurSpans;

/// The most `finish` waits for the last batch. A dead collector must not hold a finished run open.
const FLUSH_WITHIN: Duration = Duration::from_secs(5);

/// The path the OTLP/HTTP standard appends to the collector's base address for spans.
const TRACES_PATH: &str = "/v1/traces";

/// Holds the exporter for the life of the run. Dropping it flushes, but a process that leaves through `std::process::exit` never
/// drops anything, so such a caller ends with [`Exporter::finish`].
#[must_use = "dropping the exporter at once stops it; hold it to the end of main and call finish"]
pub struct Exporter {
    provider: Option<SdkTracerProvider>,
    crates: Arc<[&'static str]>,
    tally: Arc<Tally>,
}

/// The exporter would not start from the address it was given. An address that is well formed but down is not found here: it shows
/// as an ERROR line from the SDK per failed batch, and the run goes on.
#[derive(Debug, thiserror::Error)]
pub enum StartFailed {
    #[error("the collector address {0:?} is not http://host:port: only plain http is built in (a loopback collector), no TLS")]
    NotPlainHttp(String),
    #[error("the collector address {0:?} already ends in {TRACES_PATH}: give the base address, the exporter adds the path")]
    HasPath(String),
    #[error("the exporter would not start: {0}")]
    Exporter(String),
}

/// Spans of the run never reached the collector, so the run's traces are incomplete. The counts are what this process saw: `ended` spans
/// closed, `delivered` of them were acknowledged by the collector.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{} of {} spans never reached the collector ({} delivered): {}", .ended.saturating_sub(*.delivered), .ended, .delivered, .cause)]
pub struct FlushFailed {
    pub ended: u64,
    pub delivered: u64,
    pub cause: Cause,
}

/// Where the lost spans went, as far as the counters can tell. The three numbers do not add up to `ended - delivered` when `finish` ran
/// out of time, because a batch still in flight is neither delivered nor refused yet; it is counted in `never_sent`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cause {
    /// Spans in batches the collector refused or never answered, after the SDK's own retries.
    pub export_failed: u64,
    /// Spans no export was ever tried for: the batch queue (2,048 waiting) was full when they closed and the SDK discarded them, or
    /// [`FLUSH_WITHIN`] ran out first.
    pub never_sent: u64,
    /// The SDK's own shutdown error, when it gave one (a timeout, for one).
    pub shutdown: Option<String>,
}

impl std::fmt::Display for Cause {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} refused by the collector, {} never sent (queue full, or {FLUSH_WITHIN:?} ran out)", self.export_failed, self.never_sent)?;
        match &self.shutdown {
            Some(why) => write!(f, "; shutdown said: {why}"),
            None => Ok(()),
        }
    }
}

impl Exporter {
    /// `collector` is the base address of an OTLP/HTTP collector, such as `http://127.0.0.1:4318`. `None`, or blank, is off.
    /// `crates` are the crates whose spans may leave, spelled as they appear in `module_path!()` (underscores, not hyphens).
    pub fn start(service: &'static str, collector: Option<&str>, crates: impl IntoIterator<Item = &'static str>) -> Result<Self, StartFailed> {
        let crates: Arc<[&'static str]> = crates.into_iter().collect();
        let tally = Arc::new(Tally::default());
        let Some(base) = collector.map(str::trim).filter(|c| !c.is_empty()) else {
            return Ok(Self { provider: None, crates, tally });
        };
        let endpoint = traces_address(base)?;
        // `OTEL_EXPORTER_OTLP_PROTOCOL` is ignored by this version (the crate feature fixes http/protobuf): do not set it. The timeout and
        // batch-delay variables are still read by the SDK itself. The blocking client is built on its own thread, which is what makes
        // this safe to call inside `#[tokio::main]`.
        let exporter = opentelemetry_otlp::SpanExporter::builder()
            .with_http()
            .with_endpoint(endpoint)
            .build()
            .map_err(|e| StartFailed::Exporter(e.to_string()))?;
        let provider = measuring(Arc::clone(&tally))
            .with_batch_exporter(Delivered { inner: exporter, tally: Arc::clone(&tally) })
            // An explicit name wins over OTEL_SERVICE_NAME; OTEL_RESOURCE_ATTRIBUTES still merges.
            .with_resource(Resource::builder().with_service_name(service).build())
            .build();
        Ok(Self { provider: Some(provider), crates, tally })
    }

    /// The layer to add to the registry, or `None` when off. The caller's other layers must carry their OWN filters (a per-layer
    /// `with_filter`): a global one would drop these spans before this layer ever saw them.
    pub fn layer<S>(&self) -> Option<impl Layer<S> + Send + Sync + 'static>
    where
        S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
    {
        self.provider.as_ref().map(|p| layer_over(p, Arc::clone(&self.crates)))
    }

    /// Sends what is still waiting, stops the exporter, and says so if any span the run made did not reach the collector.
    pub fn finish(mut self) -> Result<(), FlushFailed> {
        self.shut_down()
    }

    fn shut_down(&mut self) -> Result<(), FlushFailed> {
        let Some(provider) = self.provider.take() else { return Ok(()) };
        let shutdown = provider.shutdown_with_timeout(FLUSH_WITHIN).err().map(|e| e.to_string());
        let counts = self.tally.read();
        let lost = counts.ended.saturating_sub(counts.delivered);
        if lost == 0 && shutdown.is_none() {
            return Ok(());
        }
        Err(FlushFailed {
            ended: counts.ended,
            delivered: counts.delivered,
            cause: Cause { export_failed: counts.refused, never_sent: lost.saturating_sub(counts.refused), shutdown },
        })
    }
}

/// The provider every export path builds on, with what a measurement must not leave to the shell: the sampler and the span limits. The
/// SDK's defaults read `OTEL_TRACES_SAMPLER` and `OTEL_SPAN_*_COUNT_LIMIT`, so `always_off` left in a terminal by an earlier experiment, or a
/// limit of 0, would make a graded run export nothing, or spans with no attributes, and `finish` could not tell (a span never started is
/// not a span lost). An explicit builder call wins over the variable.
fn measuring(tally: Arc<Tally>) -> TracerProviderBuilder {
    SdkTracerProvider::builder().with_sampler(Sampler::AlwaysOn).with_span_limits(SpanLimits::default()).with_span_processor(Ended(tally))
}

impl Drop for Exporter {
    fn drop(&mut self) {
        if let Err(lost) = self.shut_down() {
            // No subscriber is guaranteed to exist any more to carry this.
            eprintln!("trace-export: {lost}");
        }
    }
}

fn traces_address(base: &str) -> Result<String, StartFailed> {
    if !base.starts_with("http://") {
        return Err(StartFailed::NotPlainHttp(base.to_owned()));
    }
    let base = base.trim_end_matches('/');
    if base.ends_with(TRACES_PATH) {
        return Err(StartFailed::HasPath(base.to_owned()));
    }
    Ok(format!("{base}{TRACES_PATH}"))
}

fn layer_over<S>(p: &SdkTracerProvider, crates: Arc<[&'static str]>) -> impl Layer<S> + Send + Sync + 'static
where
    S: Subscriber + for<'a> LookupSpan<'a> + Send + Sync,
{
    tracing_opentelemetry::layer::<S>()
        .with_tracer(p.tracer("trace-export"))
        // The defaults add six attributes (and their allocations) to every span.
        .with_location(false)
        .with_threads(false)
        .with_target(false)
        // Nothing here uses OTel context; the default attaches one on every enter and exit.
        .with_context_activation(false)
        .with_filter(OurSpans(crates))
}

#[cfg(test)]
mod tests {
    use super::{traces_address, StartFailed};

    #[test]
    fn the_standard_path_is_added_to_a_base_address() {
        assert!(matches!(traces_address("http://127.0.0.1:4318"), Ok(a) if a == "http://127.0.0.1:4318/v1/traces"));
        assert!(matches!(traces_address("http://127.0.0.1:4318/"), Ok(a) if a == "http://127.0.0.1:4318/v1/traces"));
    }

    #[test]
    fn an_address_that_cannot_work_is_refused_not_guessed() {
        assert!(matches!(traces_address("https://collector:4318"), Err(StartFailed::NotPlainHttp(_))));
        assert!(matches!(traces_address("127.0.0.1:4318"), Err(StartFailed::NotPlainHttp(_))));
        assert!(matches!(traces_address("http://127.0.0.1:4318/v1/traces"), Err(StartFailed::HasPath(_))));
    }
}
