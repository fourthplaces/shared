# attest-derive

Procedural macro crate providing `#[derive(Question)]` and `#[derive(Encode)]` for [`attest`](../README.md).

## The problem

Content-addressed caching and staleness tracking fail silently when a field is forgotten from a question hash, when a tuple struct swaps two unnamed fields, when a `kind` label contains invisible Unicode characters or mixed scripts, or when an upstream `Attestation` is accidentally linked without checking what question it was actually about.

`attest-derive` enforces these invariants at macro-expansion and compile time:

- **Every field accounted for:** Plain fields go into the `QuestionId`; `#[question(upstream, about = ...)]` fields go into the basis and are type-checked against what they are about; `#[question(state)]` fields record `Versioned<T>` external state.
- **Compile-time `kind` validation:** Uses `unicode-security` (UTS #39) and `unicode-normalization` (NFC) at expansion time so malformed, uppercase, non-NFC, or mixed-script `kind` strings are compile errors.
- **Unambiguous canonical encoding:** Rejects multi-field tuple structs (no field names) and encodes `#[derive(Encode)]` structs/enums under their type/module path and variant name.
- **`Question::named(...)` helper:** Automatically generates a named-fields constructor for non-generic questions with upstream/state fields so downstream `about = ...` expressions can identify them without holding their upstream attestations.

## How to use it

You do not need to depend on `attest-derive` directly—`attest` re-exports `#[derive(Question)]` and `#[derive(Encode)]` at its crate root:

```rust
use attest::{Attestation, Encode, Question, Versioned};

#[derive(Encode)]
struct DocId(String);

#[derive(Question)]
#[question(kind = "example.doc.v1", output = String)]
struct Document {
    id: DocId,
    body: String,
}

#[derive(Question)]
#[question(kind = "example.review.v1", output = bool)]
struct Review {
    document: Document,
    #[question(upstream, about = self.document)]
    summary: Attestation<Document, String>,
    #[question(state)]
    rubric: Versioned<&'static str>,
}
```

See [`attest/README.md`](../README.md) for complete documentation, wire format details, and runnable doctests.
