use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// A single read-only artifact presented to the human reviewer.
///
/// Contains strictly 4 pure media primitives — zero domain nouns. All locked/immutable facts
/// (recipient, portal URL, amount, branch, commit SHA) live here so they are visually locked
/// and cryptographically pinned in `expected_digest`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReviewArtifact {
    /// Locked key/value rows (e.g. destination, amount, repo/branch, SHA).
    Fields {
        title: String,
        rows: Vec<(String, String)>,
    },
    /// Prose, unified diffs, BlindVerifier grade sheets, message previews, or reports.
    Markdown { title: String, body: String },
    /// Photo, screenshot, diagram, PDF, or audio clip (validated to safe URI schemes).
    Media {
        title: String,
        mime: String,
        uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        caption: Option<String>,
    },
    /// Custom agent-built visual preview rendered strictly inside `<iframe sandbox="" srcdoc="...">`
    /// with zero scripts, zero same-origin, zero form submission, and zero top navigation.
    SandboxedHtml { title: String, html: String },
}

/// One selectable option for [`InputField::Select`] or [`InputField::MultiSelect`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

/// One editable human input field rendered strictly in the trusted outer host UI.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum InputField {
    Text {
        id: String,
        label: String,
        #[serde(default)]
        default: String,
        #[serde(default)]
        required: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
    },
    TextArea {
        id: String,
        label: String,
        #[serde(default)]
        default: String,
        #[serde(default)]
        required: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        placeholder: Option<String>,
    },
    Select {
        id: String,
        label: String,
        options: Vec<InputOption>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        default: Option<String>,
        #[serde(default = "default_true")]
        required: bool,
    },
    MultiSelect {
        id: String,
        label: String,
        options: Vec<InputOption>,
        #[serde(default)]
        default: Vec<String>,
        #[serde(default)]
        min: Option<usize>,
        #[serde(default)]
        max: Option<usize>,
    },
    Bool {
        id: String,
        label: String,
        #[serde(default)]
        default: bool,
    },
}

fn default_true() -> bool {
    true
}

impl InputField {
    /// Returns the field's unique identifier within the gate.
    pub fn id(&self) -> &str {
        match self {
            Self::Text { id, .. }
            | Self::TextArea { id, .. }
            | Self::Select { id, .. }
            | Self::MultiSelect { id, .. }
            | Self::Bool { id, .. } => id,
        }
    }
}

/// Typed human answer for a single [`InputField`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InputValue {
    Bool(bool),
    MultiSelected(Vec<String>),
    Text(String),
}

/// Pure value envelope describing a human-in-the-loop review gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReviewGate {
    pub id: String,
    pub scope: String,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub artifacts: Vec<ReviewArtifact>,
    #[serde(default)]
    pub inputs: Vec<InputField>,
    #[serde(default = "default_approve_label")]
    pub approve_label: String,
    #[serde(default = "default_cancel_label")]
    pub cancel_label: String,
    #[serde(default)]
    pub allow_revise: bool,
    #[serde(default)]
    pub hands_on_only: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

fn default_approve_label() -> String {
    "Approve".to_string()
}

fn default_cancel_label() -> String {
    "Cancel".to_string()
}

/// Cryptographically digest-bound human response submitted for a [`ReviewGate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateResponse {
    pub gate_id: String,
    pub expected_digest: String,
    pub approved: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revise_note: Option<String>,
    #[serde(default)]
    pub values: BTreeMap<String, InputValue>,
    #[serde(default)]
    pub responder: String,
    #[serde(default)]
    pub decided_at: u64,
}

impl GateResponse {
    /// Returns `true` when the human requested a revision rather than approving or cancelling.
    pub fn is_revise(&self) -> bool {
        !self.approved
            && self
                .revise_note
                .as_deref()
                .is_some_and(|s| !s.trim().is_empty())
    }
}

/// Recommended transport-blind UX rendering mode derived directly from a [`ReviewGate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SurfacePresentation {
    /// Zero inputs and no heavy visual/HTML artifacts: render inline `[Approve] [Cancel]`.
    InlineConfirm,
    /// Exactly 1 `Select` input with <= 4 options and no heavy HTML/media: render inline option buttons.
    InlineSingleSelect,
    /// Rich artifacts (`SandboxedHtml`, `Media`, long `Markdown`) or multi-field/checkbox/editable form:
    /// deep-link to `/gate/<id>` review page.
    WebReviewPage,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ReviewGateError {
    #[error("gate id mismatch: expected `{expected}`, got `{actual}`")]
    GateIdMismatch { expected: String, actual: String },
    #[error("digest mismatch: gate payload changed since preview (bait-and-switch blocked)")]
    DigestMismatch,
    #[error("duplicate input field id `{0}` in gate definition")]
    DuplicateFieldId(String),
    #[error("unknown input field `{0}` in response")]
    UnknownField(String),
    #[error("required field `{0}` is missing or empty")]
    MissingRequiredField(String),
    #[error("field `{field}` has incompatible value type")]
    WrongValueType { field: String },
    #[error("field `{field}` selected invalid option `{option}`")]
    InvalidOption { field: String, option: String },
    #[error("field `{field}` requires at least {min} selection(s), got {actual}")]
    TooFewSelections {
        field: String,
        min: usize,
        actual: usize,
    },
    #[error("field `{field}` allows at most {max} selection(s), got {actual}")]
    TooManySelections {
        field: String,
        max: usize,
        actual: usize,
    },
    #[error("gate expired at epoch {expires_at} (current epoch {now})")]
    Expired { expires_at: u64, now: u64 },
    #[error("revision requested on a gate that does not allow revisions")]
    ReviseNotAllowed,
    #[error("revise_note cannot be empty when requesting changes")]
    EmptyReviseNote,
    #[error("gate requires direct hands-on completion (remote approve disabled)")]
    HandsOnRequired,
}
