use std::fmt;

use uuid::Uuid;

/// The stable id of a stored place. One `PlaceId` per (provider, feature_id) pair.
///
/// Decodes from Postgres as `UUID` via `#[sqlx(transparent)]`. `as_uuid` exposes the raw value
/// for display and wire serialization; there is no constructor — `Places::save` returns the
/// local stored id, and typed database reads can reopen it. Holding the value alone is not an
/// existence proof: SQLx can decode any UUID that appears in a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, sqlx::Type)]
#[sqlx(transparent)]
pub struct PlaceId(Uuid);

impl PlaceId {
    /// The raw UUID, for display and for layers that need to pass it over the wire.
    pub fn as_uuid(self) -> Uuid {
        self.0
    }
}

impl fmt::Display for PlaceId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&self.0, f)
    }
}
