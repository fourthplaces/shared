# fourthplaces/shared

Shared, domain-free libraries used across Fourth Places repositories (`rootsignal`, `omono`, `unplug`, `daybook`).

## Layout

- `rust/` — Rust workspace (`Cargo.toml` at repo root)
  - [`rust/ai-client`](rust/ai-client/README.md) (+ [`rust/ai-client/derive`](rust/ai-client/derive/README.md)) — budget-enforced, typed, multi-vendor AI calls (`json`, `decide`, `embed`, `transcribe`, `chat`) with `#[derive(Choices)]`, `Picture`, `CallStarts`, and `fakes` testkit
  - [`rust/attest`](rust/attest/README.md) (+ [`rust/attest/derive`](rust/attest/derive/README.md)) — content-addressed answer provenance, basis tracking, and staleness detection with `#[derive(Question)]` and `#[derive(Encode)]`
  - [`rust/budget`](rust/budget/README.md) — hold/settle money counter and wallet ledger enforcing payer day caps, allowances, nested caps, and idempotent side-effect spending
  - [`rust/clock`](rust/clock/README.md) — one source of wall-clock and monotonic time (`Clock`, `Time`, `Stopwatch`, and `testkit` deterministic clocks)
  - [`rust/collab-guard`](rust/collab-guard/README.md) — domain-free localhost security guard, token-fenced lease table, proof-token identity with cascade revocation, HMAC-signed `ProxyPrincipal`, monotonic `PresenceSwitchboard<P>`, `ControlBaton`, 6-message `SurfacePort` contract, and opt-in `http` first-poll + continuous revocation stream fences
  - [`rust/disclosure`](rust/disclosure) — pure, zero-I/O fail-closed data disclosure policy (`LocalOnly` default, transitive derivation intersection, and compile-time `Exportable<T>` proof token)
  - [`rust/durable`](rust/durable/README.md) (+ [`rust/durable/derive`](rust/durable/derive/README.md)) — crash-recoverable journaled event execution, event-tree settlement, and replay across PostgreSQL, SQLite, and in-memory stores
  - [`rust/fault`](rust/fault/README.md) — pure, zero-I/O, domain-free failure taxonomy (`Code`, `Blame`, `RetryHint`, `Lasts`, `Basis`), bounded head+tail stream capture, compile-time anti-leak `MemberView`/`OperatorView`, and replay-safe recovery policy (`decide_next`)
  - [`rust/keyframe`](rust/keyframe/README.md) — domain-free anchored keyframes, non-collapsing locked invariants, signed decisions, and starvation-proof capacity-bounded window selection for append-only streams
  - [`rust/live-view`](rust/live-view/README.md) — live snapshot + patch stream protocol (Rust host, structural codecs, `project`/`proxy`, and optional `axum` HTTP/SSE delivery adapter)
  - [`rust/os-cage`](rust/os-cage/README.md) — zero-dependency, zero-`unsafe` OS-kernel subprocess caging primitives (Seatbelt SBPL escaping, Linux `bwrap` PID-ns probe, ambient-secret env scrubbing, short `0700` tmpdirs, process-group teardown)
  - [`rust/review-gate`](rust/review-gate/README.md) — pure, domain-free multi-modal human-in-the-loop `ReviewGate` schema (4 read-only media primitives × composable human inputs), canonical SHA-256 digest binding, validator, and `<iframe sandbox="">` HTML renderer
  - [`rust/seal`](rust/seal) — pure, zero-I/O `XChaCha20-Poly1305` envelope AEAD encryption, typed `FieldLabel` / `context_aad` binding, domain-separated HMAC/SHA-256 digests, and `KmsEnvelope` port
  - [`rust/secret-file`](rust/secret-file) — crash-safe, TOCTOU-free `0600` secret file persistence (`O_CREAT|O_EXCL`, advisory lock, symlink/hardlink refusal, `Zeroizing` buffers, `fsync`, atomic `rename`)
  - [`rust/surface-stream`](rust/surface-stream/README.md) — zero-dependency 12-byte binary WebSocket surface stream wire codec + embedded macOS `SurfaceStreamCore.swift`
  - [`rust/trace-export`](rust/trace-export/README.md) — timing-only OTLP/HTTP protobuf `tracing` span exporter with strict crate allowlisting and loss accounting
- [`swift/`](swift/README.md) — dependency-free Apple platform sources
  - `swift/SurfacePort.swift` — medium-agnostic 6-message `SurfacePort` v1 types and in-process SwiftUI bridge
  - `swift/SurfaceStreamCore.swift` — composable `SurfaceWire`, `SurfaceH264Encoder` (`VideoToolbox`), and `SurfaceWebSocketHub` (`NWListener`) primitives
- `ts/` — npm workspace (`package.json` at repo root)
  - [`ts/live-view`](ts/live-view/README.md) (`@fourthplaces/live-view`) — live snapshot + patch stream client, codecs, and `@fourthplaces/live-view/http` HTTP/SSE adapter paired with `rust/live-view`
  - [`ts/machine`](ts/machine/README.md) (`@fourthplaces/machine`) — deterministic unidirectional state machine (`createMachine`, `reducers`, React 19 bindings, and test helpers) shared across Unplug, Omono, and Dotwork
  - [`ts/surface-port`](ts/surface-port/README.md) (`@fourthplaces/surface-port`) — medium-agnostic 6-message `SurfacePort` v1 protocol (`.`) and strict Web/Tauri `postMessage` adapter (`./browser`) paired with `rust/collab-guard` and `swift/SurfacePort.swift`
  - [`ts/surface-stream`](ts/surface-stream/README.md) (`@fourthplaces/surface-stream`) — zero-dependency 12-byte binary wire codec (`.`) and WebCodecs + lossless PNG `<canvas>` decoder (`./browser`) paired with `rust/surface-stream` and `swift/SurfaceStreamCore.swift`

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
