use crate::EventId;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// The payload is an arbitrary consumer-defined value, encoded by its typed handler.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", content = "value", rename_all = "snake_case")]
pub(crate) enum Entry {
    Returned(Value),
    Emitted(EventId),
}
