# fourthplaces/shared

Shared, domain-free libraries used across Fourth Places repositories (`rootsignal`, `omono`, `unplug`, `daybook`).

## Layout

- `rust/` — Rust workspace (`Cargo.toml` at repo root)
  - `rust/clock` — one source of time (`Clock`, `Time`, testkit clocks)
  - `rust/durable` (+ `rust/durable/derive`) — generic Postgres durable job execution, chaining, and replay
  - `rust/keyframe` — domain-free anchored keyframes, non-collapsing invariants, signed decisions, and capacity-bounded window selection for append-only streams
  - `rust/live-view` — live snapshot + patch stream protocol (Rust host, codecs, and optional `axum` HTTP/SSE delivery adapter)
  - `rust/trace-export` — OTLP tracing export layer
- `ts/` — npm workspace (`package.json` at repo root)
  - `ts/live-view` (`@fourthplaces/live-view`) — live snapshot + patch stream client, codecs, and `@fourthplaces/live-view/http` HTTP/SSE adapter paired with `rust/live-view`
  - `ts/machine` (`@fourthplaces/machine`) — deterministic unidirectional state machine (`createMachine`, `reducers`, React bindings, and test helpers) shared across Unplug, Omono, and Dotwork

## Admission rules

A library belongs here only when:
1. At least two repositories consume it (or are about to).
2. It contains zero product rules and zero product-specific database columns.
3. Its public API is stable enough that consumers are not constantly bumping commit pins.
4. Any SQL migrations are strictly append-only once committed here.

## Consuming from Rust

Pin to a commit hash in your `Cargo.toml`:

```toml
clock = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>" }
durable = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>" }
```

To edit a shared crate alongside an app locally, override it in `.cargo/config.toml`:

```toml
[patch."https://github.com/fourthplaces/shared.git"]
clock = { path = "../shared/rust/clock" }
durable = { path = "../shared/rust/durable" }
```

## Checks

```sh
cargo check --workspace --all-targets
cargo test --workspace
npm test
```
