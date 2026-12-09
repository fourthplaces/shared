# ai-client-derive

Procedural macro crate providing `#[derive(Choices)]` for [`ai-client`](../README.md).

## The problem

When running closed-choice classification across TypeSafe's Jev and an LLM fallback prompt, maintaining separate string tables for Jev labels, JSON Schema `enum` values, and `serde::Deserialize` keys invites drift—and default serde errors can accidentally echo untrusted model text.

`#[derive(Choices)]` generates all three from one Rust enum at compile time:

- `ai_client::Choices` with canonical `snake_case` option keys (`OPTIONS` + `key(self)`).
- `serde::Deserialize` matching exact keys only (without echoing raw input in error messages).
- `schemars::JsonSchema` emitting an inline `{"type": "string", "enum": [...]}` schema.

## How to use it

You do not need to depend on `ai-client-derive` directly—`ai-client` re-exports `#[derive(Choices)]` at its crate root:

```rust
use ai_client::Choices;

#[derive(Choices, Clone, Copy, Debug, PartialEq, Eq)]
enum Priority {
    #[choice("Immediate production outage or data loss.")]
    Urgent,
    #[choice("Standard bug or feature request.")]
    Routine,
    #[choice("Out of scope or spam.")]
    Ignore,
}
```

### Compile-time rules

- Must be a **non-generic, fieldless enum** with **at least 2 variants**.
- Variant names convert to `snake_case` (`HasDecision` → `"has_decision"`, `URLKind` → `"url_kind"`); duplicate keys fail to compile.
- At most one `#[choice("...")]` attribute per variant, and its text must be non-empty.

See [`ai-client/README.md`](../README.md) for full `Check` and `ai.decide(...)` examples.
