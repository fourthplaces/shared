# `fault`

Pure, zero-I/O, domain-free failure taxonomy (`unsafe_code = "forbid"` via workspace lints),
bounded stream capture, audience-fenced outbound views, and replay-safe recovery policy.

## Core Rule

> A `Fault` describes what is known. The host decides what happens next. Each recipient receives
> only an authorized projection.

## Guarantees

1. **Zero domain coupling:** Contains no vendor names, CLI stderr regexes, database schemas, OAuth
   flows, or UI widgets. Works identically for subprocesses, HTTP APIs, sandboxes, build tools, or
   background jobs.
2. **Code is the registry:** `Code` + exhaustive `Code::descriptor(self)` define every stable wire
   slug, fixed operator description, and policy tuple. Callers branch on the small frozen policy
   enums (`Blame`, `RetryHint`, `Lasts`, `Basis`), never on `Code`.
3. **Compile-time anti-leak boundaries:**
   - `Fault` is a tiny `Copy` value with **no `Display` implementation** (`format!("{fault}")` does
     not compile).
   - `CapturedStream` and `Evidence` intentionally implement **neither `Serialize`, `Debug`,
     `Display`, nor `disclosure::Disclosed`**, so raw diagnostics cannot be accidentally serialized
     or passed to `disclosure::Exportable::authorize`.
   - `MemberView` has zero fields capable of holding runtime strings, paths, codes, or operator
     actions, and `project_member` does not even accept a `RunFailure`.
4. **Provenance & replay safety:**
   - `Basis::{Runtime, StructuredProtocol}` may drive automated recovery; `TextHint` and
     `Unclassified` never drive blind retries.
   - `decide_next` requires explicit `ReplaySafety::Safe` before permitting `RetrySame` or
     `TryNextTarget`.
