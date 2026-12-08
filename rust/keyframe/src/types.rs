use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Default generator identifier for the zero-LLM deterministic folder.
pub const DETERMINISTIC_MADE_BY: &str = "deterministic-v1";

/// Maximum active locked invariants carried per stream.
pub const MAX_ACTIVE_INVARIANTS: usize = 20;

/// Maximum character length of a single locked invariant.
pub const MAX_INVARIANT_CHARS: usize = 240;

/// Maximum retained entries in `ruled_out` and `open` lists.
pub const MAX_LIST_ITEMS: usize = 25;

/// Maximum character length of `Keyframe::focus`.
pub const MAX_FOCUS_CHARS: usize = 600;

fn default_true() -> bool {
    true
}

/// Relative importance of a stream item when trimming a verbatim tail to fit a budget.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ItemPriority {
    #[default]
    Normal,
    /// High-signal items (e.g. human turns, user critiques, verified leads, failures)
    /// prioritized ahead of routine turns when trimming to a budget.
    High,
}

/// Borrowed view of one item in any append-only numbered stream.
///
/// Callers map their native rows (chat messages, arrow replies, design transactions,
/// watcher runs) without copying them into a separate table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamItem<'a> {
    pub seq: u64,
    pub author: &'a str,
    pub text: &'a str,
    pub priority: ItemPriority,
    /// RFC 3339 timestamp string.
    pub at: &'a str,
}

/// A locked constraint or non-goal mechanically carried forward verbatim across
/// every new [`Keyframe`] on a stream until explicitly revoked.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LockedInvariant {
    pub id: String,
    pub text: String,
    pub locked_by: String,
    /// When true, only [`LockAuthority::Owner`] may revoke this invariant.
    #[serde(default)]
    pub owner_locked: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    #[serde(default = "default_true")]
    pub active: bool,
}

/// An append-only settled decision or verified finding with rationale and
/// optional temporal superseding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SignedDecision {
    pub id: String,
    pub topic: String,
    pub choice: String,
    pub rationale: String,
    #[serde(default)]
    pub signed_by: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_ref: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

/// A structured milestone anchored at `through_seq` on an opaque append-only stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Keyframe {
    pub id: String,
    /// Opaque stream key owned by the caller (e.g. `"node:n1"`, `"edge:e4"`, `"board:b1"`).
    pub stream_id: String,
    /// Covers raw stream items `1..=through_seq` (`0` for anchor-only keyframes).
    pub through_seq: u64,
    /// Optional opaque item id corresponding to `through_seq` (e.g. `up_to_message_id` or `tx_id`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_item_id: Option<String>,
    #[serde(default)]
    pub invariants: Vec<LockedInvariant>,
    #[serde(default)]
    pub focus: String,
    #[serde(default)]
    pub decisions: Vec<SignedDecision>,
    #[serde(default)]
    pub ruled_out: Vec<String>,
    #[serde(default)]
    pub open: Vec<String>,
    /// Versioned generator id (e.g. `"deterministic-v1"` or `"anchored-llm-v1"`).
    pub made_by: String,
    /// RFC 3339 timestamp string.
    pub created_at: String,
}

impl Keyframe {
    /// Creates an empty anchor keyframe (useful for board/project shared anchors at `through_seq = 0`).
    pub fn empty_anchor(
        id: impl Into<String>,
        stream_id: impl Into<String>,
        made_by: impl Into<String>,
        created_at: impl Into<String>,
    ) -> Result<Self, KeyframeError> {
        let id = check_non_empty("id", id.into())?;
        let stream_id = check_non_empty("stream_id", stream_id.into())?;
        let made_by = check_non_empty("made_by", made_by.into())?;
        let created_at = check_non_empty("created_at", created_at.into())?;
        Ok(Self {
            id,
            stream_id,
            through_seq: 0,
            through_item_id: None,
            invariants: Vec::new(),
            focus: String::new(),
            decisions: Vec::new(),
            ruled_out: Vec::new(),
            open: Vec::new(),
            made_by,
            created_at,
        })
    }

    /// Returns all currently active locked invariants.
    pub fn active_invariants(&self) -> impl Iterator<Item = &LockedInvariant> {
        self.invariants.iter().filter(|inv| inv.active)
    }

    /// Returns all non-superseded signed decisions.
    pub fn active_decisions(&self) -> impl Iterator<Item = &SignedDecision> {
        self.decisions
            .iter()
            .filter(|dec| dec.superseded_by.is_none())
    }
}

/// A decision proposed during a fold, optionally superseding an earlier decision id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DecisionDraft {
    pub decision: SignedDecision,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes: Option<String>,
}

/// Fold output produced either by [`crate::fold_deterministic`] or an external LLM via
/// [`crate::build_fold_prompt`] + [`crate::parse_fold_draft`].
///
/// Notice `invariants` is deliberately absent: locked invariants are carried forward
/// mechanically by [`crate::advance_keyframe`] and can never be dropped by a summarizer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyframeDraft {
    #[serde(default)]
    pub focus: String,
    #[serde(default)]
    pub decisions: Vec<DecisionDraft>,
    #[serde(default)]
    pub ruled_out: Vec<String>,
    #[serde(default)]
    pub open: Vec<String>,
    pub made_by: String,
}

/// Freshness of a stream's latest keyframe relative to the caller's expected generator id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KeyframeStatus {
    Missing,
    Current,
    Stale,
}

/// Authority presented when revoking a [`LockedInvariant`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockAuthority<'a> {
    /// Unconditional authority (e.g. a human, operator, or editorial owner).
    Owner,
    /// A scoped actor that may only revoke its own non-owner locks or locks owned
    /// by an id explicitly listed in `can_revoke_ids`.
    Scoped {
        actor_id: &'a str,
        can_revoke_ids: &'a [&'a str],
    },
}

/// Character and item budget governing [`crate::select_window`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowBudget {
    /// Target total character budget for anchors + keyframe + verbatim tail combined.
    pub max_total_chars: usize,
    /// Minimum newest tail items always retained verbatim (prevents keyframe starvation).
    pub min_tail_items: usize,
    /// Maximum tail items included even when items are very short.
    pub max_tail_items: usize,
}

impl WindowBudget {
    /// Dynamic capacity-aware budget scaled to a target model's context window.
    ///
    /// Allocates roughly 12% of usable context (~4 chars/token, clamped to `6_000..=28_000` chars)
    /// so small local models (64K) get a crisp 4–6 turn overlap while large hosted models
    /// (200K–1M) carry richer verbatim recent history.
    pub fn for_context_tokens(context_tokens: Option<u32>) -> Self {
        let Some(tokens) = context_tokens else {
            return Self {
                max_total_chars: 16_000,
                min_tail_items: 2,
                max_tail_items: 14,
            };
        };
        if tokens <= 65_536 {
            Self {
                max_total_chars: 6_500,
                min_tail_items: 2,
                max_tail_items: 6,
            }
        } else if tokens <= 262_144 {
            Self {
                max_total_chars: 16_000,
                min_tail_items: 2,
                max_tail_items: 16,
            }
        } else {
            Self {
                max_total_chars: 26_000,
                min_tail_items: 3,
                max_tail_items: 24,
            }
        }
    }
}

/// Pure selection result produced by [`crate::select_window`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SelectedWindow {
    /// Chronologically ordered indices into the caller's `tail_items` slice.
    pub included_indices: Vec<usize>,
    /// Sequence number of the earliest included tail item, if any.
    pub included_from_seq: Option<u64>,
    /// Number of eligible tail items (`seq > keyframe.through_seq`) omitted to fit the budget.
    pub omitted_count: usize,
    /// Approximate total character length of anchors + keyframe + selected tail.
    pub approx_chars: usize,
}

impl SelectedWindow {
    /// Empty selection (handy when formatting only the keyframe preamble for direct API callers).
    pub fn empty() -> Self {
        Self::default()
    }
}

/// Validation and invariant-enforcement errors returned by `keyframe` operations.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum KeyframeError {
    #[error("{field} must not be empty")]
    EmptyText { field: &'static str },
    #[error("{field} must not contain a NUL byte")]
    NulByte { field: &'static str },
    #[error("invariant `{id}` exceeds {MAX_INVARIANT_CHARS} characters ({actual})")]
    InvariantTooLong { id: String, actual: usize },
    #[error("stream `{stream_id}` already has {MAX_ACTIVE_INVARIANTS} active locked invariants")]
    InvariantCapReached { stream_id: String },
    #[error("invariant `{id}` not found")]
    InvariantNotFound { id: String },
    #[error("duplicate {kind} id `{id}`")]
    DuplicateId { kind: &'static str, id: String },
    #[error("invariant `{id}` is owner-locked or outside actor authority")]
    AuthorityDenied { id: String },
    #[error("through_seq {next} cannot move backward before previous {prev}")]
    NonMonotonicSeq { prev: u64, next: u64 },
    #[error("stream_id `{next}` does not match previous keyframe stream `{prev}`")]
    StreamMismatch { prev: String, next: String },
    #[error("superseded decision `{id}` not found")]
    DecisionNotFound { id: String },
    #[error("decision `{id}` is already superseded by `{by}`")]
    DecisionAlreadySuperseded { id: String, by: String },
    #[error("invalid fold JSON: {reason}")]
    InvalidFoldJson { reason: String },
}

pub(crate) fn check_non_empty(field: &'static str, raw: String) -> Result<String, KeyframeError> {
    if raw.contains('\0') {
        return Err(KeyframeError::NulByte { field });
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(KeyframeError::EmptyText { field });
    }
    Ok(trimmed.to_string())
}

pub(crate) fn check_optional_text(
    field: &'static str,
    raw: Option<String>,
) -> Result<Option<String>, KeyframeError> {
    match raw {
        None => Ok(None),
        Some(val) => {
            if val.contains('\0') {
                return Err(KeyframeError::NulByte { field });
            }
            let trimmed = val.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_string()))
            }
        }
    }
}

pub(crate) fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (idx, ch) in text.chars().enumerate() {
        if idx >= max_chars {
            break;
        }
        out.push(ch);
    }
    out
}
