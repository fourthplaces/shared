use serde::{Deserialize, Serialize};

/// Frozen attribution of where a failure originated.
///
/// Hosts and surfaces branch on this enum rather than matching on individual [`Code`] variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Blame {
    /// The caller's input or cancellation caused the stop.
    Input,
    /// A rate, size, or deadline boundary was exceeded.
    Limit,
    /// An external or upstream dependency failed or returned an invalid protocol frame.
    Dependency,
    /// Local host configuration, credentials, binary installation, or isolation setup failed.
    Setup,
    /// A monetary or quota balance prevented execution.
    Budget,
    /// A security, disclosure, or approval policy explicitly denied execution.
    Policy,
    /// Cause could not be established from trustworthy runtime or protocol signals.
    Unknown,
}

/// Scheduling guidance for repeating the same target.
///
/// **Not permission to replay:** callers must independently establish [`crate::ReplaySafety::Safe`]
/// before repeating any operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RetryHint {
    /// Repeating the exact same operation unchanged will fail again.
    NotUnchanged,
    /// Transient condition; bounded backoff may succeed if replay is safe.
    Backoff,
    /// Cause is unknown; do not blindly loop on the same target.
    Unknown,
}

/// Expected persistence of a fault on a dependency, used to inform host circuit-breaker state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Lasts {
    /// Scoped to this attempt or resource only; does not open a dependency-wide circuit breaker.
    Attempt,
    /// Dependency should cool down until `retry_after_ms` (or host default backoff) elapses.
    ForRetryAfter,
    /// Dependency stays blocked until an operator or state change resolves the condition.
    UntilFixed,
}

/// Provenance of a [`crate::Fault`] classification.
///
/// Only [`Basis::Runtime`] and [`Basis::StructuredProtocol`] are authoritative enough to drive
/// automatic retries or dependency-wide circuit breakers. [`Basis::TextHint`] and
/// [`Basis::Unclassified`] remain advisory for operators only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Basis {
    /// Established directly by OS, supervisor, isolation, or timer facts (e.g. `ENOENT`, `E2BIG`, timeout).
    Runtime,
    /// Established by a documented structured protocol (e.g. HTTP status, structured error frame, status probe).
    StructuredProtocol,
    /// Advisory match from unstructured output text; never authoritative for automatic recovery.
    TextHint,
    /// No structured signal established a specific cause.
    Unclassified,
}

impl Basis {
    /// True iff this classification provenance is trustworthy enough to drive automated state transitions.
    #[must_use]
    pub const fn is_authoritative(self) -> bool {
        matches!(self, Self::Runtime | Self::StructuredProtocol)
    }
}

/// Closed, domain-free catalog of stable operational condition codes.
///
/// Wire strings are immutable once published. Unknown wire codes from newer peers deserialize
/// safely as [`Code::Unknown`] so older clients never fail to decode an [`crate::OperatorView`].
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
pub enum Code {
    #[serde(rename = "auth.missing")]
    AuthMissing,
    #[serde(rename = "auth.rejected")]
    AuthRejected,
    #[serde(rename = "access.denied")]
    AccessDenied,
    #[serde(rename = "payment.required")]
    PaymentRequired,
    #[serde(rename = "input.too_large")]
    InputTooLarge,
    #[serde(rename = "output.too_large")]
    OutputTooLarge,
    #[serde(rename = "input.rejected")]
    InputRejected,
    #[serde(rename = "launch.missing")]
    LaunchMissing,
    #[serde(rename = "launch.too_large")]
    LaunchTooLarge,
    #[serde(rename = "launch.failed")]
    LaunchFailed,
    #[serde(rename = "isolation.failed")]
    IsolationFailed,
    #[serde(rename = "rate.limited")]
    RateLimited,
    #[serde(rename = "dependency.unavailable")]
    Unavailable,
    #[serde(rename = "deadline.exceeded")]
    DeadlineExceeded,
    #[serde(rename = "protocol.invalid")]
    ProtocolInvalid,
    #[serde(rename = "policy.disclosure")]
    PolicyDisclosure,
    #[serde(rename = "policy.approval_required")]
    PolicyApprovalRequired,
    #[serde(rename = "operation.cancelled")]
    Cancelled,
    #[serde(rename = "process.failed")]
    ProcessFailed,
    #[serde(rename = "failure.unknown")]
    Unknown,
}

/// Fixed intrinsic metadata tuple owned by a [`Code`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Descriptor {
    pub wire: &'static str,
    pub blame: Blame,
    pub retry_hint: RetryHint,
    pub lasts: Lasts,
    /// Intrinsic diagnostic specificity used as a default tie-breaker when selecting a primary
    /// fault across attempts (specific causes outrank generic `ProcessFailed` / `Unknown`).
    /// Hosts with custom prioritization can override ranking via [`crate::RunFailure::primary_fault_by`].
    pub specificity: u8,
    /// Fixed neutral operator description (never runtime text, paths, vendor names, or persona copy).
    pub operator_message: &'static str,
}

impl Code {
    /// Complete catalog of every defined [`Code`], in canonical order.
    pub const ALL: &'static [Self] = &[
        Self::AuthMissing,
        Self::AuthRejected,
        Self::AccessDenied,
        Self::PaymentRequired,
        Self::InputTooLarge,
        Self::OutputTooLarge,
        Self::InputRejected,
        Self::LaunchMissing,
        Self::LaunchTooLarge,
        Self::LaunchFailed,
        Self::IsolationFailed,
        Self::RateLimited,
        Self::Unavailable,
        Self::DeadlineExceeded,
        Self::ProtocolInvalid,
        Self::PolicyDisclosure,
        Self::PolicyApprovalRequired,
        Self::Cancelled,
        Self::ProcessFailed,
        Self::Unknown,
    ];

    /// Authoritative descriptor for this code.
    #[must_use]
    pub const fn descriptor(self) -> Descriptor {
        match self {
            Self::AuthMissing => Descriptor {
                wire: "auth.missing",
                blame: Blame::Setup,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::UntilFixed,
                specificity: 95,
                operator_message: "No credentials are configured for this dependency.",
            },
            Self::AuthRejected => Descriptor {
                wire: "auth.rejected",
                blame: Blame::Setup,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::UntilFixed,
                specificity: 95,
                operator_message: "Authentication was rejected by the dependency.",
            },
            Self::AccessDenied => Descriptor {
                wire: "access.denied",
                blame: Blame::Policy,
                retry_hint: RetryHint::NotUnchanged,
                // Per-resource authorization denials must not trip a dependency-wide breaker.
                lasts: Lasts::Attempt,
                specificity: 90,
                operator_message: "The configured credentials do not have permission for this operation.",
            },
            Self::PaymentRequired => Descriptor {
                wire: "payment.required",
                blame: Blame::Budget,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::UntilFixed,
                specificity: 90,
                operator_message: "The account balance or spending limit prevented execution.",
            },
            Self::InputTooLarge => Descriptor {
                wire: "input.too_large",
                blame: Blame::Limit,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::Attempt,
                specificity: 75,
                operator_message: "The input exceeded the maximum supported size.",
            },
            Self::OutputTooLarge => Descriptor {
                wire: "output.too_large",
                blame: Blame::Limit,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::Attempt,
                specificity: 75,
                operator_message: "The dependency output exceeded the local capture limit.",
            },
            Self::InputRejected => Descriptor {
                wire: "input.rejected",
                blame: Blame::Input,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::Attempt,
                specificity: 70,
                operator_message: "The input was rejected as invalid.",
            },
            Self::LaunchMissing => Descriptor {
                wire: "launch.missing",
                blame: Blame::Setup,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::UntilFixed,
                specificity: 85,
                operator_message: "The required executable was not found.",
            },
            Self::LaunchTooLarge => Descriptor {
                wire: "launch.too_large",
                blame: Blame::Limit,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::Attempt,
                specificity: 85,
                operator_message: "The operating system rejected launch because arguments or environment exceeded platform limits.",
            },
            Self::LaunchFailed => Descriptor {
                wire: "launch.failed",
                blame: Blame::Setup,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::Attempt,
                specificity: 70,
                operator_message: "The operating system failed to start the process.",
            },
            Self::IsolationFailed => Descriptor {
                wire: "isolation.failed",
                blame: Blame::Setup,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::UntilFixed,
                specificity: 92,
                operator_message: "Required isolation could not be established; execution was refused.",
            },
            Self::RateLimited => Descriptor {
                wire: "rate.limited",
                blame: Blame::Limit,
                retry_hint: RetryHint::Backoff,
                lasts: Lasts::ForRetryAfter,
                specificity: 80,
                operator_message: "Requests are currently being rate-limited.",
            },
            Self::Unavailable => Descriptor {
                wire: "dependency.unavailable",
                blame: Blame::Dependency,
                retry_hint: RetryHint::Backoff,
                lasts: Lasts::ForRetryAfter,
                specificity: 65,
                operator_message: "The dependency could not be reached or returned a transient error.",
            },
            Self::DeadlineExceeded => Descriptor {
                wire: "deadline.exceeded",
                blame: Blame::Limit,
                retry_hint: RetryHint::Backoff,
                lasts: Lasts::Attempt,
                specificity: 60,
                operator_message: "The operation exceeded its deadline.",
            },
            Self::ProtocolInvalid => Descriptor {
                wire: "protocol.invalid",
                blame: Blame::Dependency,
                retry_hint: RetryHint::Unknown,
                lasts: Lasts::Attempt,
                specificity: 55,
                operator_message: "The dependency ended without a valid structured response.",
            },
            Self::PolicyDisclosure => Descriptor {
                wire: "policy.disclosure",
                blame: Blame::Policy,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::Attempt,
                specificity: 88,
                operator_message: "Disclosure policy forbids routing this operation to the selected target.",
            },
            Self::PolicyApprovalRequired => Descriptor {
                wire: "policy.approval_required",
                blame: Blame::Policy,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::Attempt,
                specificity: 88,
                operator_message: "Explicit approval is required before this operation may proceed.",
            },
            Self::Cancelled => Descriptor {
                wire: "operation.cancelled",
                blame: Blame::Input,
                retry_hint: RetryHint::NotUnchanged,
                lasts: Lasts::Attempt,
                specificity: 40,
                operator_message: "The operation was cancelled.",
            },
            Self::ProcessFailed => Descriptor {
                wire: "process.failed",
                blame: Blame::Unknown,
                retry_hint: RetryHint::Unknown,
                lasts: Lasts::Attempt,
                specificity: 20,
                operator_message: "The process exited unsuccessfully without a recognized diagnostic.",
            },
            Self::Unknown => Descriptor {
                wire: "failure.unknown",
                blame: Blame::Unknown,
                retry_hint: RetryHint::Unknown,
                lasts: Lasts::Attempt,
                specificity: 10,
                operator_message: "The operation failed without a recognized diagnostic.",
            },
        }
    }

    /// Stable dot-separated wire identifier (e.g. `"auth.rejected"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.descriptor().wire
    }

    /// Parse a wire identifier back into a [`Code`].
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        let needle = raw.trim();
        Self::ALL.iter().copied().find(|c| c.as_str() == needle)
    }
}

impl<'de> Deserialize<'de> for Code {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::parse(&raw).unwrap_or(Self::Unknown))
    }
}
