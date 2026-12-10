use serde::{Deserialize, Serialize};
use std::fmt;
use std::time::Duration;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    Retryable,
    /// Retryable failure whose next attempt must wait at least `secs` seconds before becoming
    /// claimable again, releasing worker slots in the meantime.
    RetryAfter { secs: u32 },
    Permanent,
}

impl FailureClass {
    pub fn is_retryable(self) -> bool {
        matches!(self, Self::Retryable | Self::RetryAfter { .. })
    }

    /// Delay before the next retry attempt, or `None` when the failure is permanent.
    pub fn retry_delay(self) -> Option<Duration> {
        match self {
            Self::Retryable => Some(Duration::ZERO),
            Self::RetryAfter { secs } => Some(Duration::from_secs(u64::from(secs))),
            Self::Permanent => None,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, thiserror::Error)]
#[error("{reason}")]
pub struct Failure {
    pub class: FailureClass,
    pub reason: String,
}
impl Failure {
    pub fn retryable(reason: impl fmt::Display) -> Self {
        Self {
            class: FailureClass::Retryable,
            reason: reason.to_string(),
        }
    }
    /// Retryable failure that waits at least `delay` before the delivery becomes claimable again.
    /// Non-zero sub-second delays round up to 1 second so callers asking to back off never spin.
    pub fn retry_after(delay: Duration, reason: impl fmt::Display) -> Self {
        let secs = if delay.is_zero() {
            0
        } else {
            let whole = delay
                .as_secs()
                .saturating_add(u64::from(delay.subsec_nanos() > 0));
            u32::try_from(whole).unwrap_or(u32::MAX)
        };
        Self {
            class: if secs == 0 {
                FailureClass::Retryable
            } else {
                FailureClass::RetryAfter { secs }
            },
            reason: reason.to_string(),
        }
    }
    pub fn permanent(reason: impl fmt::Display) -> Self {
        Self {
            class: FailureClass::Permanent,
            reason: reason.to_string(),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("storage failed: {0}")]
    Storage(String),
    #[error("serialization failed: {0}")]
    Serialization(String),
    #[error("the root key already identifies different input")]
    Conflict,
    #[error("unknown root key")]
    UnknownKey,
    #[error("execution no longer owns this delivery")]
    LostOwnership,
    #[error("the handler changed its saved operation sequence")]
    ReplayMismatch,
    #[error("registration refused: {0}")]
    Registration(String),
    #[error("invalid setting: {0}")]
    Setting(String),
    #[error("this operation requires a PostgreSQL store")]
    PostgreSqlRequired,
    #[error("saved state is inconsistent: {0}")]
    Invariant(String),
}
impl Error {
    pub(crate) fn failure(&self) -> Failure {
        match self {
            Self::Storage(_) => Failure::retryable(self),
            _ => Failure::permanent(self),
        }
    }
}
#[cfg(feature = "pg")]
impl From<sqlx::Error> for Error {
    fn from(value: sqlx::Error) -> Self {
        Self::Storage(value.to_string())
    }
}
#[cfg(feature = "sqlite")]
impl From<rusqlite::Error> for Error {
    fn from(value: rusqlite::Error) -> Self {
        Self::Storage(value.to_string())
    }
}
impl From<serde_json::Error> for Error {
    fn from(value: serde_json::Error) -> Self {
        Self::Serialization(value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn failure_class_serde_preserves_legacy_strings_and_roundtrips_retry_after() -> Result<(), Error>
    {
        let retryable: FailureClass = serde_json::from_str("\"retryable\"")?;
        assert_eq!(retryable, FailureClass::Retryable);
        assert!(retryable.is_retryable());
        assert_eq!(retryable.retry_delay(), Some(Duration::ZERO));

        let permanent: FailureClass = serde_json::from_str("\"permanent\"")?;
        assert_eq!(permanent, FailureClass::Permanent);
        assert!(!permanent.is_retryable());
        assert_eq!(permanent.retry_delay(), None);

        let delayed = Failure::retry_after(Duration::from_millis(250), "busy");
        assert_eq!(delayed.class, FailureClass::RetryAfter { secs: 1 });
        assert!(delayed.class.is_retryable());
        assert_eq!(delayed.class.retry_delay(), Some(Duration::from_secs(1)));
        let json = serde_json::to_string(&delayed)?;
        let decoded: Failure = serde_json::from_str(&json)?;
        assert_eq!(decoded, delayed);

        let zero = Failure::retry_after(Duration::ZERO, "now");
        assert_eq!(zero.class, FailureClass::Retryable);
        Ok(())
    }
}
