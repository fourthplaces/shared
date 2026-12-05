use serde::{de::DeserializeOwned, Deserialize, Serialize};
use std::{fmt, sync::Arc};
use uuid::Uuid;

/// NAME is a persisted wire identity, independent of the Rust type's spelling.
pub trait Event: Serialize + DeserializeOwned + Send + Sync + 'static {
    const NAME: &'static str;
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Key(Uuid);
impl Key {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
    pub fn from_uuid(value: Uuid) -> Self {
        Self(value)
    }
    pub fn as_uuid(self) -> Uuid {
        self.0
    }
}
impl Default for Key {
    fn default() -> Self {
        Self::new()
    }
}
impl fmt::Display for Key {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EventId(pub(crate) Uuid);
impl EventId {
    pub fn as_uuid(self) -> Uuid {
        self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Receipt {
    pub key: Key,
    pub event: EventId,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Succeeded,
    Failed,
}
impl Outcome {
    pub(crate) fn from_failed(failed: bool) -> Self {
        if failed {
            Self::Failed
        } else {
            Self::Succeeded
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "outcome", rename_all = "snake_case")]
pub enum Status {
    Running,
    Settled(Outcome),
}

/// Produced by the runtime after ordinary reactions and their descendants settle.
/// Its own completion reactions are excluded from this prerequisite outcome.
#[derive(Debug)]
#[non_exhaustive]
pub struct Settled<E> {
    pub event: Arc<E>,
    pub outcome: Outcome,
}

#[derive(Default)]
pub(crate) struct EventTypes(std::sync::Mutex<std::collections::HashMap<String, std::any::TypeId>>);
impl EventTypes {
    pub(crate) fn insert(
        &self,
        name: &str,
        identity: std::any::TypeId,
    ) -> Result<(), crate::Error> {
        if name.trim().is_empty() {
            return Err(crate::Error::Registration("event name is empty".into()));
        }
        let mut types = self.0.lock().map_err(|error| {
            crate::Error::Invariant(format!("event types lock poisoned: {error}"))
        })?;
        match types.entry(name.into()) {
            std::collections::hash_map::Entry::Vacant(entry) => {
                entry.insert(identity);
                Ok(())
            }
            std::collections::hash_map::Entry::Occupied(entry) if *entry.get() == identity => {
                Ok(())
            }
            _ => Err(crate::Error::Registration(format!(
                "event wire identity {name} names two Rust types"
            ))),
        }
    }
    pub(crate) fn check<E: Event>(&self) -> Result<(), crate::Error> {
        self.insert(E::NAME, std::any::TypeId::of::<E>())
    }
}
