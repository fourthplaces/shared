use serde::{Deserialize, Serialize};
use std::fmt;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FailureClass {
    Retryable,
    Permanent,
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
