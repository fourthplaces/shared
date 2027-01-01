#[cfg(feature = "disclosure")]
use disclosure::{Disclosed, DisclosurePolicy};
use serde::{de, Deserialize, Deserializer, Serialize};

use crate::capture::EvidenceRef;
use crate::code::{Basis, Blame, Code, Lasts, RetryHint};
use crate::fault::{ChainStop, RunFailure, StatusDetail};

/// Version of the outbound [`MemberView`] and [`OperatorView`] JSON wire contract.
pub const WIRE_SCHEMA_VERSION: u16 = 1;

/// Opaque, non-semantic public reference shown to users and operators (e.g. `"r_7m4q"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct PublicReference(String);

impl PublicReference {
    /// Validate an opaque reference (`[A-Za-z0-9_-]{1,32}`).
    #[must_use]
    pub fn new(raw: impl Into<String>) -> Option<Self> {
        let s = raw.into();
        let trimmed = s.trim();
        if trimmed.is_empty()
            || trimmed.len() > 32
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return None;
        }
        Some(Self(trimmed.to_string()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for PublicReference {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).ok_or_else(|| de::Error::custom("invalid public reference"))
    }
}

/// Trusted, operator-visible component label (e.g. `"Primary"`, `"Storage"`, `"Gateway"`).
///
/// Must originate from trusted adapter metadata, never from raw stderr or untrusted input.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct ComponentLabel(String);

impl ComponentLabel {
    /// Validate a short printable label (`[A-Za-z0-9 @._:-]{1,48}`, no control chars or path separators).
    #[must_use]
    pub fn new(raw: impl Into<String>) -> Option<Self> {
        let s = raw.into();
        let trimmed = s.trim();
        if trimmed.is_empty()
            || trimmed.len() > 48
            || trimmed.contains("..")
            || !trimmed.bytes().all(|b| {
                b.is_ascii_alphanumeric()
                    || matches!(b, b' ' | b'@' | b'.' | b'_' | b'-' | b':')
            })
        {
            return None;
        }
        Some(Self(trimmed.to_string()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ComponentLabel {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).ok_or_else(|| de::Error::custom("invalid component label"))
    }
}

/// Opaque server-side action handle. Possessing an [`ActionRef`] grants zero authority on its own;
/// the host re-authorizes principal, scope, revision, and expiry on execution.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize)]
#[serde(transparent)]
pub struct ActionRef(String);

impl ActionRef {
    #[must_use]
    pub fn new(raw: impl Into<String>) -> Option<Self> {
        let s = raw.into();
        let trimmed = s.trim();
        if trimmed.is_empty()
            || trimmed.len() > 64
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
        {
            return None;
        }
        Some(Self(trimmed.to_string()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl<'de> Deserialize<'de> for ActionRef {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).ok_or_else(|| de::Error::custom("invalid action reference"))
    }
}

/// Finite public states visible to end users and shared rooms.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberState {
    WaitingForOperator,
    RetryScheduled,
    NeedsConfirmation,
    InputRejected,
    Failed,
    NotSaved,
    Cancelled,
}

impl MemberState {
    /// Complete catalog of every [`MemberState`].
    pub const ALL: &'static [Self] = &[
        Self::WaitingForOperator,
        Self::RetryScheduled,
        Self::NeedsConfirmation,
        Self::InputRejected,
        Self::Failed,
        Self::NotSaved,
        Self::Cancelled,
    ];

    /// Fixed neutral sentence for end users and shared channels (zero runtime strings or persona copy).
    #[must_use]
    pub const fn fixed_sentence(self) -> &'static str {
        match self {
            Self::WaitingForOperator => {
                "This operation cannot continue until an operator restores service."
            }
            Self::RetryScheduled => {
                "The service is temporarily busy. This operation is queued to retry automatically."
            }
            Self::NeedsConfirmation => {
                "This operation requires explicit confirmation before proceeding."
            }
            Self::InputRejected => {
                "The submitted input was rejected and could not be processed."
            }
            Self::Failed => "This operation could not be completed. Please try again later.",
            Self::NotSaved => {
                "This operation could not be completed or saved. Please try again later."
            }
            Self::Cancelled => "This operation was cancelled.",
        }
    }
}

/// Actions an end user / shared-room participant may request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MemberActionKind {
    ViewStatus,
    Retry,
    Cancel,
}

/// Actions an authorized operator may request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OperatorActionKind {
    Authenticate,
    ConfigureCredential,
    CheckSetup,
    InspectDiagnostics,
    ChooseAlternative,
    Retry,
    Cancel,
}

/// Typed outbound action reference paired with its kind.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionView<K> {
    id: ActionRef,
    kind: K,
}

impl<K> ActionView<K> {
    #[must_use]
    pub fn new(id: ActionRef, kind: K) -> Self {
        Self { id, kind }
    }

    #[must_use]
    pub fn id(&self) -> &ActionRef {
        &self.id
    }

    #[must_use]
    pub fn kind(&self) -> &K {
        &self.kind
    }
}

/// Outbound projection safe for shared rooms and non-operator recipients.
///
/// Structurally cannot carry error codes, component names, paths, stderr, or operator actions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MemberView {
    schema: u16,
    reference: PublicReference,
    state: MemberState,
    message: &'static str,
    actions: Vec<ActionView<MemberActionKind>>,
}

impl MemberView {
    #[must_use]
    pub const fn schema(&self) -> u16 {
        self.schema
    }

    #[must_use]
    pub fn reference(&self) -> &PublicReference {
        &self.reference
    }

    #[must_use]
    pub const fn state(&self) -> MemberState {
        self.state
    }

    #[must_use]
    pub const fn message(&self) -> &'static str {
        self.message
    }

    #[must_use]
    pub fn actions(&self) -> &[ActionView<MemberActionKind>] {
        &self.actions
    }
}

impl<'de> Deserialize<'de> for MemberView {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            schema: u16,
            reference: PublicReference,
            state: MemberState,
            #[serde(default)]
            actions: Vec<ActionView<MemberActionKind>>,
        }
        let wire = Wire::deserialize(deserializer)?;
        if wire.schema != WIRE_SCHEMA_VERSION {
            return Err(de::Error::custom("unsupported fault wire schema version"));
        }
        // Always re-derive `message` from `state.fixed_sentence()`, discarding any untrusted wire string.
        Ok(project_member(wire.reference, wire.state, wire.actions))
    }
}

/// Per-attempt summary inside an [`OperatorView`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorAttemptView {
    component: ComponentLabel,
    code: Code,
    basis: Basis,
    blame: Blame,
    retry_hint: RetryHint,
    lasts: Lasts,
    message: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    status: Option<StatusDetail>,
    #[serde(skip_serializing_if = "Option::is_none")]
    retry_after_ms: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    evidence_ref: Option<EvidenceRef>,
}

impl OperatorAttemptView {
    #[must_use]
    pub fn component(&self) -> &ComponentLabel {
        &self.component
    }

    #[must_use]
    pub const fn code(&self) -> Code {
        self.code
    }

    #[must_use]
    pub const fn basis(&self) -> Basis {
        self.basis
    }

    #[must_use]
    pub const fn blame(&self) -> Blame {
        self.blame
    }

    #[must_use]
    pub const fn retry_hint(&self) -> RetryHint {
        self.retry_hint
    }

    #[must_use]
    pub const fn lasts(&self) -> Lasts {
        self.lasts
    }

    #[must_use]
    pub const fn message(&self) -> &'static str {
        self.message
    }

    #[must_use]
    pub const fn status(&self) -> Option<StatusDetail> {
        self.status
    }

    #[must_use]
    pub const fn retry_after_ms(&self) -> Option<u32> {
        self.retry_after_ms
    }

    #[must_use]
    pub fn evidence_ref(&self) -> Option<&EvidenceRef> {
        self.evidence_ref.as_ref()
    }
}

impl<'de> Deserialize<'de> for OperatorAttemptView {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            component: ComponentLabel,
            code: Code,
            basis: Basis,
            #[serde(default)]
            status: Option<StatusDetail>,
            #[serde(default)]
            retry_after_ms: Option<u32>,
            #[serde(default)]
            evidence_ref: Option<EvidenceRef>,
        }
        let wire = Wire::deserialize(deserializer)?;
        let desc = wire.code.descriptor();
        // Always re-derive descriptor metadata and `message` from `code`, ignoring untrusted wire prose.
        Ok(Self {
            component: wire.component,
            code: wire.code,
            basis: wire.basis,
            blame: desc.blame,
            retry_hint: desc.retry_hint,
            lasts: desc.lasts,
            message: desc.operator_message,
            status: wire.status,
            retry_after_ms: wire.retry_after_ms,
            evidence_ref: wire.evidence_ref,
        })
    }
}

/// Outbound projection for an authorized operator destination (private DM, ephemeral message,
/// local terminal, or operator-authorized endpoint). Never posted into shared rooms.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct OperatorView {
    schema: u16,
    reference: PublicReference,
    state: MemberState,
    stop: ChainStop,
    primary_code: Code,
    primary_blame: Blame,
    primary_message: &'static str,
    attempts: Vec<OperatorAttemptView>,
    actions: Vec<ActionView<OperatorActionKind>>,
}

impl OperatorView {
    #[must_use]
    pub const fn schema(&self) -> u16 {
        self.schema
    }

    #[must_use]
    pub fn reference(&self) -> &PublicReference {
        &self.reference
    }

    #[must_use]
    pub const fn state(&self) -> MemberState {
        self.state
    }

    #[must_use]
    pub const fn stop(&self) -> ChainStop {
        self.stop
    }

    #[must_use]
    pub const fn primary_code(&self) -> Code {
        self.primary_code
    }

    #[must_use]
    pub const fn primary_blame(&self) -> Blame {
        self.primary_blame
    }

    #[must_use]
    pub const fn primary_message(&self) -> &'static str {
        self.primary_message
    }

    #[must_use]
    pub fn attempts(&self) -> &[OperatorAttemptView] {
        &self.attempts
    }

    #[must_use]
    pub fn actions(&self) -> &[ActionView<OperatorActionKind>] {
        &self.actions
    }
}

impl<'de> Deserialize<'de> for OperatorView {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        struct Wire {
            schema: u16,
            reference: PublicReference,
            state: MemberState,
            #[serde(default = "default_stop")]
            stop: ChainStop,
            primary_code: Code,
            #[serde(default)]
            attempts: Vec<OperatorAttemptView>,
            #[serde(default)]
            actions: Vec<ActionView<OperatorActionKind>>,
        }
        fn default_stop() -> ChainStop {
            ChainStop::NeedsOperator
        }
        let wire = Wire::deserialize(deserializer)?;
        if wire.schema != WIRE_SCHEMA_VERSION {
            return Err(de::Error::custom("unsupported fault wire schema version"));
        }
        let desc = wire.primary_code.descriptor();
        Ok(Self {
            schema: WIRE_SCHEMA_VERSION,
            reference: wire.reference,
            state: wire.state,
            stop: wire.stop,
            primary_code: wire.primary_code,
            primary_blame: desc.blame,
            primary_message: desc.operator_message,
            attempts: wire.attempts,
            actions: wire.actions,
        })
    }
}

/// Construct a [`MemberView`] strictly from public state and member actions.
///
/// Notice this function intentionally does **not** accept a [`RunFailure`] or [`crate::Fault`]:
/// internal diagnostics cannot enter the member payload by construction.
#[must_use]
pub fn project_member(
    reference: PublicReference,
    state: MemberState,
    actions: Vec<ActionView<MemberActionKind>>,
) -> MemberView {
    MemberView {
        schema: WIRE_SCHEMA_VERSION,
        reference,
        state,
        message: state.fixed_sentence(),
        actions,
    }
}

/// Construct an [`OperatorView`] from a typed [`RunFailure`].
#[must_use]
pub fn project_operator(
    reference: PublicReference,
    state: MemberState,
    failure: &RunFailure,
    actions: Vec<ActionView<OperatorActionKind>>,
) -> OperatorView {
    let primary = failure.primary_fault();
    let p_desc = primary.descriptor();
    let attempts = failure
        .attempts
        .iter()
        .map(|a| {
            let f = a.outcome.fault();
            let d = f.descriptor();
            OperatorAttemptView {
                component: a.component.clone(),
                code: f.code,
                basis: f.basis,
                blame: d.blame,
                retry_hint: d.retry_hint,
                lasts: d.lasts,
                message: d.operator_message,
                status: a.outcome.status(),
                retry_after_ms: f.retry_after_ms,
                evidence_ref: a.outcome.evidence().cloned(),
            }
        })
        .collect();
    OperatorView {
        schema: WIRE_SCHEMA_VERSION,
        reference,
        state,
        stop: failure.stop,
        primary_code: primary.code,
        primary_blame: p_desc.blame,
        primary_message: p_desc.operator_message,
        attempts,
        actions,
    }
}

/// Policy-bound outbound report wrapper ensuring [`DisclosurePolicy`] survives projection.
///
/// Redacting or projecting into [`MemberView`] or [`OperatorView`] never downgrades a `LocalOnly`
/// policy; callers still pass `ScopedReport<V>` through `disclosure::Exportable::authorize`.
#[cfg(feature = "disclosure")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScopedReport<V> {
    policy: DisclosurePolicy,
    view: V,
}

#[cfg(feature = "disclosure")]
impl<V> ScopedReport<V> {
    #[must_use]
    pub fn new(policy: DisclosurePolicy, view: V) -> Self {
        Self { policy, view }
    }

    #[must_use]
    pub fn view(&self) -> &V {
        &self.view
    }

    #[must_use]
    pub fn into_view(self) -> V {
        self.view
    }
}

#[cfg(feature = "disclosure")]
impl<V> Disclosed for ScopedReport<V> {
    fn disclosure(&self) -> &DisclosurePolicy {
        &self.policy
    }
}
