# `fault`

Pure, zero-I/O, domain-free failure taxonomy (`unsafe_code = "forbid"` via workspace lints),
bounded stream capture, audience-fenced outbound views, and replay-safe recovery decisions.

## Core Rule

> A `Fault` describes what is known. The host decides what happens next. Each recipient receives
> only an authorized projection.

## Guarantees

1. **Zero domain or persona coupling:** Contains no vendor names, CLI stderr regexes, chatbot
   personas, database schemas, OAuth flows, or UI widgets. Works identically for child processes,
   HTTP/RPC proxies, sandboxes, build tools, or background jobs.
2. **Transport-agnostic evidence & status:** `EvidencePayload::{Process, Response, Stream}` and
   `StatusDetail::{ExitCode, HttpStatus, OsError}` model both process and network failures cleanly.
3. **Explicit host policy:** Universal safety invariants (`Cancelled`, `ReplaySafety::NeedsReconciliation`,
   and `Basis::is_authoritative` gating) are enforced unconditionally in `decide_next`; topology and
   service choices (`fallback_on_isolation_failure`, `fallback_on_input_rejected`,
   `park_unknown_for_operator`) are explicit fields on `RecoveryPolicy`.
4. **Compile-time anti-leak boundaries:**
   - `Fault` is a tiny `Copy` value with **no `Display` implementation** (`format!("{fault}")` does
     not compile).
   - `CapturedStream`, `EvidencePayload`, and `Evidence` intentionally implement **neither
     `Serialize`, `Debug`, `Display`, nor `disclosure::Disclosed`**.
   - `MemberView` cannot carry error codes, component labels, paths, raw stderr, or operator
     actions, and `project_member` does not accept a `RunFailure` (`PublicReference` and
     `ActionRef` carry validated opaque IDs supplied by the host).
5. **Optional `disclosure` integration:** Enable the opt-in `disclosure` feature for
   `ScopedReport<V: OutboundView>` implementing `disclosure::Disclosed` (with redacted `Debug`,
   no `Serialize`, and view extraction strictly via `ScopedReport::into_authorized`); default
   builds require only `serde`.
