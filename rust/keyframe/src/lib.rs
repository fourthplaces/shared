//! `keyframe`: domain-free anchored keyframes, non-collapsing locked invariants,
//! append-only signed decisions, and capacity-bounded window selection over any
//! append-only stream of numbered items.
//!
//! Pure zero-I/O library (`serde` + `thiserror` only): callers own storage
//! (`rusqlite`, `sqlx`, Postgres, JSON) and model transport, while `keyframe`
//! enforces anti-collapse invariants, monotonic locks, temporal decision
//! superseding, and starvation-proof dynamic window selection.

mod fold_prompt;
mod ops;
mod types;
mod window;

pub use fold_prompt::{build_fold_prompt, parse_fold_draft};
pub use ops::{
    advance_keyframe, fold_deterministic, keyframe_status, lock_invariant, record_decision,
    revoke_invariant,
};
pub use types::{
    DecisionDraft, ItemPriority, Keyframe, KeyframeDraft, KeyframeError, KeyframeStatus,
    LockAuthority, LockedInvariant, SelectedWindow, SignedDecision, StreamItem, WindowBudget,
    DETERMINISTIC_MADE_BY, MAX_ACTIVE_INVARIANTS, MAX_FOCUS_CHARS, MAX_INVARIANT_CHARS,
    MAX_LIST_ITEMS,
};
pub use window::{format_window_markdown, select_window};
