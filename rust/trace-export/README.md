# trace-export

Timing-only OTLP/HTTP protobuf `tracing` span exporter for local loopback collectors, with strict crate allowlisting, environment-hardened sampling, and explicit span-loss accounting.

## The problem

Wiring OpenTelemetry directly into an application introduces four common traps:

- **Accidental data leakage:** Exporting tracing *events* alongside spans ships error messages, URLs, credentials, or user text to a collector.
- **Silent blinding via shell env vars:** Stray `OTEL_TRACES_SAMPLER=always_off`, `OTEL_SPAN_ATTRIBUTE_COUNT_LIMIT=0`, or `OTEL_SERVICE_NAME` variables in a developer's shell silently drop spans or rename services.
- **Silent span drops on exit:** Calling `shutdown()` without accounting hides queue overflows and refused batches, or hangs process exit indefinitely when the collector is down.
- **`filter_fn` + `tracing-opentelemetry` footguns:** Global filters drop spans before the OTel layer sees them, and naive closure filters can silently drop spans under `tracing-opentelemetry`.

`trace-export` solves all four in a single leaf crate (zero in-tree dependencies):

- **Off by default:** Passing `None` or a blank endpoint creates no provider, no exporter thread, and no socket (`layer()` returns `None`; `finish()` returns `Ok(())`).
- **Strict span-only crate allowlist:** Exports **only spans** (zero events) from caller-listed crates at `DEBUG` or coarser (`ERROR`, `WARN`, `INFO`, `DEBUG`), matching exact `target == krate` or `krate::*` without prefix collisions (`"archive"` never matches `"archive_tools"`).
- **Environment-proof measurement:** Pins `Sampler::AlwaysOn`, `SpanLimits::default()`, and `service.name` directly on the SDK provider.
- **Bounded flush & complete loss accounting:** `finish()` flushes with a 5-second ceiling so a dead collector never hangs shutdown, and returns `Err(FlushFailed { ended, delivered, cause })` distinguishing `export_failed` (collector refused) from `never_sent` (batch queue overflow or timeout).
- **Clean parent bridging:** Disables `location`, `threads`, `target`, and OTel context activation overhead; parent span IDs automatically jump across unexported intermediate spans to the nearest exported ancestor.

## How to use it

### Installation & features

```toml
[dependencies]
trace-export = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>" }

[dev-dependencies]
trace-export = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>", features = ["testkit"] }
```

- Feature `testkit`: exposes `trace_export::testkit::{in_memory, Collected, Seen, ReadFailed}` for asserting span reach, parent hierarchy, and zero-event guarantees in tests.

### Rules when wiring the subscriber

1. Pass crate names with **underscores** (as `rustc` spells `module_path!()`), e.g., `"ai_client"` rather than `"ai-client"`.
2. Pass a **plain `http://` base URL without `/v1/traces`** (e.g., `Some("http://127.0.0.1:4318")`); `trace-export` appends `/v1/traces` itself and rejects `https://` (`StartFailed::NotPlainHttp`) or pre-appended paths (`StartFailed::HasPath`).
3. Always attach filters **per-layer** on sibling layers (e.g., `fmt::layer().with_filter(...)`)—never install a global filter on the registry or it will starve `exporter.layer()`.
4. Call `exporter.finish()` explicitly before `std::process::exit` (and inside `tokio::task::spawn_blocking` when running inside an async runtime, since the blocking OTLP client flushes synchronously).

### API overview

- `Exporter::start(service, collector: Option<&str>, crates) -> Result<Exporter, StartFailed>`
- `exporter.layer::<S>() -> Option<impl Layer<S>>`
- `exporter.finish() -> Result<(), FlushFailed>`
- `StartFailed::{NotPlainHttp(String), HasPath(String), Exporter(String)}`
- `FlushFailed { ended: u64, delivered: u64, cause: Cause }` where `Cause { export_failed: u64, never_sent: u64, shutdown: Option<String> }`
- *(feature `testkit`)* `testkit::in_memory(crates) -> (Exporter, Collected)`, `collected.spans() -> Result<Vec<Seen>, ReadFailed>`

## Examples

### 1. Standard binary setup with per-layer `fmt` filtering

```rust,no_run
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt, EnvFilter, Layer};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let endpoint = std::env::var("TRACE_COLLECTOR").ok(); // e.g. "http://127.0.0.1:4318"
    let exporter = trace_export::Exporter::start(
        "scout",
        endpoint.as_deref(),
        ["archive", "budget", "scout"],
    )?;

    tracing_subscriber::registry()
        .with(exporter.layer()) // Option<Layer> is a zero-cost no-op when None
        .with(tracing_subscriber::fmt::layer().with_filter(EnvFilter::new("warn")))
        .init();

    let _span = tracing::info_span!("run_batch", items = 42).entered();
    // ... work ...
    drop(_span);

    // Flush explicitly and inspect any dropped spans:
    exporter.finish()?;
    Ok(())
}
```

### 2. Flushing cleanly inside a `#[tokio::main]` async runtime

Because OTLP/HTTP export uses a blocking client, run `exporter.finish()` on Tokio's blocking pool so it never stalls an async worker thread:

```rust,no_run
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let exporter = trace_export::Exporter::start(
        "worker",
        Some("http://127.0.0.1:4318"),
        ["worker", "ai_client"],
    )?;

    // ... install layer and run async tasks ...

    match tokio::task::spawn_blocking(move || exporter.finish()).await? {
        Ok(()) => {}
        Err(lost) => {
            eprintln!(
                "trace flush incomplete: {}/{} delivered (refused={}, never_sent={}, shutdown={:?})",
                lost.delivered,
                lost.ended,
                lost.cause.export_failed,
                lost.cause.never_sent,
                lost.cause.shutdown,
            );
        }
    }
    Ok(())
}
```

### 3. Zero-overhead off switch

Passing `None`, `Some("")`, or `Some("   ")` disables export completely with no background threads or sockets:

```rust
let exporter = trace_export::Exporter::start("cli", None, ["cli"]).unwrap();
assert!(exporter.layer::<tracing_subscriber::Registry>().is_none());
assert!(exporter.finish().is_ok());
```

### 4. Testing span reach, parent bridging, and zero-event privacy with `testkit`

```rust
use std::collections::HashMap;
use tracing_subscriber::layer::SubscriberExt;

#[test]
fn only_allowlisted_spans_export_and_never_events() {
    let (exporter, collected) = trace_export::testkit::in_memory(["alpha", "beta"]);
    let subscriber = tracing_subscriber::registry().with(exporter.layer());

    tracing::subscriber::with_default(subscriber, || {
        let outer = tracing::info_span!(target: "alpha::job", "outer").entered();
        // Events are never exported:
        tracing::error!(target: "alpha::job", secret = "do-not-leak", "boom");
        // Unlisted intermediate span is skipped; inner re-parents to outer:
        let _middle = tracing::info_span!(target: "third_party", "middle").entered();
        let _inner = tracing::debug_span!(target: "beta::step", "inner").entered();
        drop(_inner);
        drop(_middle);
        drop(outer);
    });

    let seen = collected.spans().unwrap();
    assert_eq!(seen.len(), 2);
    assert!(seen.iter().all(|s| s.events == 0));

    let by_name: HashMap<&str, &trace_export::testkit::Seen> =
        seen.iter().map(|s| (s.name.as_str(), s)).collect();
    assert_eq!(by_name["inner"].parent, Some(by_name["outer"].id));
    drop(exporter);
}
```

## What it does not do

- **No events, logs, or metrics:** Strictly timing spans only.
- **No HTTPS/TLS:** Intended for local loopback collectors over plain `http://`.
- **No distributed W3C context propagation:** Disables OTel context activation for minimal overhead.
- **No in-process span reading in production:** `testkit::in_memory` is dev/test-only behind the `testkit` feature.
