# fourthplaces/shared

Shared, domain-free libraries used across Fourth Places repositories (`rootsignal`, `omono`, `unplug`, `daybook`).

## Layout

- `rust/` — Rust workspace (`Cargo.toml` at repo root)
  - `rust/clock` — one source of time (`Clock`, `Time`, testkit clocks)
  - `rust/collab-guard` — domain-free localhost security guard, token-fenced lease table, proof-token identity with cascade revocation, HMAC-signed `ProxyPrincipal`, monotonic `PresenceSwitchboard<P>`, and 6-message `SurfacePort` contract
  - `rust/durable` (+ `rust/durable/derive`) — generic Postgres durable job execution, chaining, and replay
  - `rust/keyframe` — domain-free anchored keyframes, non-collapsing invariants, signed decisions, and capacity-bounded window selection for append-only streams
  - `rust/live-view` — live snapshot + patch stream protocol (Rust host, codecs, and optional `axum` HTTP/SSE delivery adapter)
  - `rust/surface-stream` — zero-dependency 12-byte binary WebSocket surface stream wire codec + embedded macOS `SurfaceStreamCore.swift`
  - `rust/trace-export` — OTLP tracing export layer
- `swift/` — dependency-free Apple platform sources
  - `swift/SurfacePort.swift` — medium-agnostic 6-message `SurfacePort` v1 types and in-process SwiftUI bridge
  - `swift/SurfaceStreamCore.swift` — composable `SurfaceWire`, `SurfaceH264Encoder` (`VideoToolbox`), and `SurfaceWebSocketHub` (`NWListener`) primitives
- `ts/` — npm workspace (`package.json` at repo root)
  - `ts/live-view` (`@fourthplaces/live-view`) — live snapshot + patch stream client, codecs, and `@fourthplaces/live-view/http` HTTP/SSE adapter paired with `rust/live-view`
  - `ts/machine` (`@fourthplaces/machine`) — deterministic unidirectional state machine (`createMachine`, `reducers`, React bindings, and test helpers) shared across Unplug, Omono, and Dotwork
  - `ts/surface-port` (`@fourthplaces/surface-port`) — medium-agnostic 6-message `SurfacePort` v1 protocol (`.`) and strict Web/Tauri `postMessage` adapter (`./browser`) paired with `rust/collab-guard` and `swift/SurfacePort.swift`
  - `ts/surface-stream` (`@fourthplaces/surface-stream`) — zero-dependency 12-byte binary wire codec (`.`) and WebCodecs + lossless PNG `<canvas>` decoder (`./browser`) paired with `rust/surface-stream` and `swift/SurfaceStreamCore.swift`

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
