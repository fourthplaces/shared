# keyframe

Domain-free anchored keyframes, non-collapsing locked invariants, append-only signed decisions, and starvation-proof capacity-bounded window selection for numbered append-only streams.

## The problem

Long-running coding agents and collaborative threads eventually outgrow their context window. Naive rolling summarization breaks down in predictable ways:

- **Constraint collapse:** After two or three summary folds, an LLM quietly paraphrases or drops a hard user constraint ("never mutate core from desktop").
- **Decision amnesia & contradictions:** Earlier architectural decisions get blended with later reversals so nobody knows which choice is currently active or who signed off on it.
- **Tail starvation:** A dense summary preamble crowds out the most recent messages, leaving the model blind to what was just said.
- **Cross-stream leakage:** Shared board/project rules either get copy-pasted everywhere (going stale) or cannot be cleanly excluded for clean-room evaluations.

`keyframe` replaces lossy rolling summaries with a pure, storage-agnostic Rust domain library:

- **Anti-collapse locked invariants:** `KeyframeDraft` deliberately has no `invariants` field. `advance_keyframe` mechanically carries forward every active `LockedInvariant` verbatim from the previous keyframe (capped at `MAX_ACTIVE_INVARIANTS = 20`, each `<= MAX_INVARIANT_CHARS = 240`), so a summarizer can never drop or rewrite a locked rule.
- **Monotonic lock authority:** `revoke_invariant` enforces `LockAuthority`: `Owner` may revoke any invariant; `Scoped { actor_id, can_revoke_ids }` can **never** revoke an `owner_locked` invariant and can only revoke non-owner locks created by itself or its delegated IDs.
- **Append-only signed decisions with atomic superseding:** `record_decision` appends immutable `SignedDecision`s, deduplicates `signed_by`, and when `supersedes = Some(old_id)` atomically marks `old.superseded_by = Some(new_id)` (rejecting double-superseding with `DecisionAlreadySuperseded`).
- **Monotonic stream binding:** `advance_keyframe` rejects backward `through_seq` (`NonMonotonicSeq`), mismatched `stream_id` (`StreamMismatch`), NUL bytes, and blank required fields; deduplicates `ruled_out` / `open` case-insensitively keeping newest (`MAX_LIST_ITEMS = 25`), and bounds `focus` (`MAX_FOCUS_CHARS = 600`).
- **Starvation-proof, priority-aware window selection (`select_window`):** Always guarantees the newest `min_tail_items` verbatim, then fills remaining character budget with `ItemPriority::High` items (newest-first) followed by `ItemPriority::Normal` items, returning strict chronological `included_indices` into your borrowed slice. Supports composing `shared_anchors` (e.g., board-level keyframes) or passing `&[]` for CleanRoom isolation.
- **Model-agnostic folding:** Provides both zero-LLM `fold_deterministic` (`DETERMINISTIC_MADE_BY = "deterministic-v1"`) and `build_fold_prompt` / `parse_fold_draft` for external LLM folding, plus `keyframe_status` staleness detection.

## How to use it

### Installation

```toml
[dependencies]
keyframe = { git = "https://github.com/fourthplaces/shared.git", rev = "<sha>" }
```

Zero storage, zero HTTP, zero async dependencies (`serde`, `serde_json`, `thiserror` only). All public items are re-exported flat at `keyframe::*`.

### API overview

| Area | Key items |
|---|---|
| Anchors & state | `Keyframe`, `Keyframe::empty_anchor`, `active_invariants`, `active_decisions`, `KeyframeStatus`, `keyframe_status` |
| Invariants | `LockedInvariant`, `LockAuthority::{Owner, Scoped}`, `lock_invariant`, `revoke_invariant` |
| Decisions | `SignedDecision`, `DecisionDraft`, `record_decision` |
| Folding | `StreamItem<'a>`, `ItemPriority::{Normal, High}`, `KeyframeDraft`, `DETERMINISTIC_MADE_BY`, `fold_deterministic`, `build_fold_prompt`, `parse_fold_draft`, `advance_keyframe` |
| Windowing & formatting | `WindowBudget`, `WindowBudget::for_context_tokens`, `SelectedWindow`, `select_window`, `format_window_markdown` |
| Limits | `MAX_ACTIVE_INVARIANTS` (20), `MAX_INVARIANT_CHARS` (240), `MAX_LIST_ITEMS` (25), `MAX_FOCUS_CHARS` (600) |

## Examples

### 1. Locking owner invariants and enforcing `LockAuthority` across folds

```rust
use keyframe::{
    advance_keyframe, fold_deterministic, lock_invariant, revoke_invariant, Keyframe,
    KeyframeError, LockAuthority, LockedInvariant, DETERMINISTIC_MADE_BY,
};

let now = "2026-12-07T12:00:00Z";
let mut kf1 = Keyframe::empty_anchor("kf-1", "node:lead", DETERMINISTIC_MADE_BY, now)?;

lock_invariant(
    &mut kf1,
    LockedInvariant {
        id: "inv-arch-1".into(),
        text: "Desktop UI must never mutate backend state directly.".into(),
        locked_by: "human".into(),
        owner_locked: true,
        source_ref: Some("docs/architecture.md".into()),
        active: true,
    },
)?;

// A scoped agent cannot revoke an owner-locked invariant:
let err = revoke_invariant(
    &mut kf1,
    "inv-arch-1",
    LockAuthority::Scoped { actor_id: "agent:worker", can_revoke_ids: &[] },
);
assert!(matches!(err, Err(KeyframeError::AuthorityDenied { .. })));

// Advancing to a new keyframe carries active invariants forward verbatim:
let draft = fold_deterministic(Some(&kf1), &[], Some("Ship keyframe README"));
let kf2 = advance_keyframe(Some(&kf1), "kf-2", "node:lead", draft, 12, "2026-12-07T12:05:00Z")?;
assert_eq!(kf2.active_invariants().count(), 1);
# Ok::<(), KeyframeError>(())
```

### 2. Recording signed decisions and atomically superseding an earlier choice

```rust
use keyframe::{record_decision, Keyframe, KeyframeError, SignedDecision, DETERMINISTIC_MADE_BY};

let mut kf = Keyframe::empty_anchor("kf-1", "board:main", DETERMINISTIC_MADE_BY, "2026-12-07T12:00:00Z")?;

record_decision(
    &mut kf,
    SignedDecision {
        id: "dec-1".into(),
        topic: "wire framing".into(),
        choice: "Use JSON base64 frames".into(),
        rationale: "Fastest prototype".into(),
        signed_by: vec!["human".into(), "agent:lead".into()],
        source_ref: None,
        created_at: "2026-12-07T12:01:00Z".into(),
        superseded_by: None,
    },
    None,
)?;

// Later, supersede dec-1 atomically:
record_decision(
    &mut kf,
    SignedDecision {
        id: "dec-2".into(),
        topic: "wire framing".into(),
        choice: "Use 12-byte little-endian binary header".into(),
        rationale: "Eliminates base64 CPU overhead at 60fps".into(),
        signed_by: vec!["human".into()],
        source_ref: Some("docs/SURFACE_STREAM_PROTOCOL.md".into()),
        created_at: "2026-12-07T12:30:00Z".into(),
        superseded_by: None,
    },
    Some("dec-1"),
)?;

let active: Vec<&str> = kf.active_decisions().map(|d| d.id.as_str()).collect();
assert_eq!(active, vec!["dec-2"]);
# Ok::<(), KeyframeError>(())
```

### 3. Anchored LLM folding with staleness detection

```rust
use keyframe::{
    advance_keyframe, build_fold_prompt, keyframe_status, parse_fold_draft, ItemPriority,
    Keyframe, KeyframeStatus, StreamItem,
};

fn fold_with_llm(
    prev: Option<&Keyframe>,
    new_items: &[StreamItem<'_>],
    call_llm: impl FnOnce(&str) -> String,
) -> Result<Keyframe, keyframe::KeyframeError> {
    let expected = "anchored-llm-v1";
    let _status: KeyframeStatus = keyframe_status(prev, expected); // Missing | Current | Stale

    let prompt = build_fold_prompt(prev, new_items, Some("Stabilize auth layer"), "2026-12-07");
    let raw_reply = call_llm(&prompt); // accepts raw JSON or ```json fenced block
    let draft = parse_fold_draft(&raw_reply, expected, "2026-12-07T13:00:00Z")?;

    let latest_seq = new_items.last().map(|i| i.seq).unwrap_or(0);
    advance_keyframe(prev, "kf-next", "node:auth", draft, latest_seq, "2026-12-07T13:00:00Z")
}
```

### 4. Capacity-bounded, priority-aware window selection with shared board anchors

```rust
use keyframe::{
    format_window_markdown, select_window, ItemPriority, Keyframe, SelectedWindow, StreamItem,
    WindowBudget,
};

fn build_context(
    node_kf: Option<&Keyframe>,
    board_anchor: &Keyframe,
    tail: &[StreamItem<'_>],
    model_context_tokens: Option<u32>,
    clean_room: bool,
) -> (String, SelectedWindow) {
    let budget = WindowBudget::for_context_tokens(model_context_tokens);
    let shared: &[&Keyframe] = if clean_room { &[] } else { &[board_anchor] };

    let selection = select_window(node_kf, shared, tail, budget);

    // For CLI / single-prompt harnesses: render preamble + selected tail items as markdown:
    let markdown = format_window_markdown(node_kf, shared, tail, &selection);

    // For native Messages APIs: pass SelectedWindow::empty() to format ONLY the preamble,
    // then map `selection.included_indices` into native user/assistant messages in order:
    let _preamble_only = format_window_markdown(node_kf, shared, tail, &SelectedWindow::empty());

    (markdown, selection)
}
```

### 5. Zero-LLM deterministic baseline fold

When offline, testing, or before an LLM fold runs, `fold_deterministic` produces a clean draft with zero network calls:

```rust
use keyframe::{
    advance_keyframe, fold_deterministic, ItemPriority, StreamItem, DETERMINISTIC_MADE_BY,
};

let items = [
    StreamItem { seq: 1, author: "human", text: "Audit all crates", priority: ItemPriority::High, at: "2026-12-07T10:00:00Z" },
    StreamItem { seq: 2, author: "agent", text: "Started with clock and durable", priority: ItemPriority::Normal, at: "2026-12-07T10:01:00Z" },
];

let draft = fold_deterministic(None, &items, Some("Documentation pass"));
assert_eq!(draft.made_by, DETERMINISTIC_MADE_BY);
let kf = advance_keyframe(None, "kf-1", "node:docs", draft, 2, "2026-12-07T10:02:00Z")?;
assert_eq!(kf.through_seq, 2);
# Ok::<(), keyframe::KeyframeError>(())
```

## What it does not do

- **No storage or SQL:** Callers persist `Keyframe` JSON in SQLite, Postgres, or disk however they choose.
- **No LLM HTTP client or tokenizer:** Uses a ~4 chars/token budget heuristic (`WindowBudget::for_context_tokens`) and leaves model invocation to callers.
- **Does not clone or own raw stream history:** `StreamItem<'a>` borrows your rows, and `SelectedWindow` returns indices into your slice.
