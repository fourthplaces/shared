//! Pure, zero-I/O fail-closed data disclosure policy and compile-time [`Exportable<T>`] gate.
//!
//! Solves one hidden decision cleanly without conflating export permission with transport
//! encryption or integrity taint:
//! - **Fail-closed default:** Data without explicit destination allowlists stays
//!   [`DisclosurePolicy::LocalOnly`], anchored to a named [`BoundaryId`].
//! - **Transitive derivation ([`DisclosurePolicy::intersect`]):** Summaries, excerpts, joins, and
//!   derived artifacts inherit the strict intersection of their inputs. Any `LocalOnly` input
//!   forces the derived output to `LocalOnly`—summarization never cleanses `LocalOnly`.
//! - **Policy-bound export proof ([`Disclosed`] + [`Exportable<T>`]):** [`Exportable::authorize`]
//!   ONLY accepts `T: Disclosed` and checks `value.disclosure()` directly—preventing callers from
//!   authorizing a `LocalOnly` payload using an unrelated permissive policy or swapping the payload
//!   via an unrestricted `.map()`.
//!
//! ```compile_fail
//! // `Exportable<T>` cannot be hand-constructed outside `Exportable::authorize`.
//! use disclosure::{BoundaryId, Destination, Exportable};
//! fn forge(value: String) -> Exportable<String> {
//!     Exportable {
//!         origin: BoundaryId::new("hub:a").unwrap(),
//!         destination: Destination::peer("hub:b").unwrap(),
//!         value,
//!     }
//! }
//! ```
//!
//! ```compile_fail
//! // An unlabeled plain `String` does not implement `Disclosed` and cannot be exported directly.
//! use disclosure::{Destination, Exportable};
//! fn leak_unlabeled(secret: String, dest: &Destination) {
//!     let _ = Exportable::authorize(secret, dest);
//! }
//! ```

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DisclosureError {
    #[error("boundary identifier must not be empty")]
    EmptyBoundary,
    #[error("destination identifier must not be empty")]
    EmptyDestination,
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum DisclosureDenied {
    #[error("data is strictly local to boundary `{boundary}` and cannot be exported to `{destination}`")]
    LocalOnly {
        boundary: BoundaryId,
        destination: Destination,
    },
    #[error("destination `{destination}` is not in the explicit disclosure allowlist for origin `{origin}`")]
    DestinationNotAllowed {
        origin: BoundaryId,
        destination: Destination,
    },
}

/// Explicit anchor defining what "local" means (e.g. `hub:abc`, `device:mac1`, `tenant:t1`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct BoundaryId(String);

impl<'de> Deserialize<'de> for BoundaryId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Self::new(raw).map_err(serde::de::Error::custom)
    }
}

impl BoundaryId {
    pub fn new(raw: impl Into<String>) -> Result<Self, DisclosureError> {
        let trimmed = raw.into().trim().to_string();
        if trimmed.is_empty() {
            return Err(DisclosureError::EmptyBoundary);
        }
        Ok(Self(trimmed))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for BoundaryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Typed egress destination checked against an explicit allowlist.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Destination {
    Peer { id: String },
    Room { id: String },
    Bridge { protocol: String, target: String },
    External { id: String },
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum DestinationRaw {
    Peer { id: String },
    Room { id: String },
    Bridge { protocol: String, target: String },
    External { id: String },
}

impl<'de> Deserialize<'de> for Destination {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match DestinationRaw::deserialize(deserializer)? {
            DestinationRaw::Peer { id } => Self::peer(id).map_err(serde::de::Error::custom),
            DestinationRaw::Room { id } => Self::room(id).map_err(serde::de::Error::custom),
            DestinationRaw::Bridge { protocol, target } => {
                Self::bridge(protocol, target).map_err(serde::de::Error::custom)
            }
            DestinationRaw::External { id } => Self::external(id).map_err(serde::de::Error::custom),
        }
    }
}

impl Destination {
    pub fn peer(id: impl Into<String>) -> Result<Self, DisclosureError> {
        let trimmed = id.into().trim().to_string();
        if trimmed.is_empty() {
            return Err(DisclosureError::EmptyDestination);
        }
        Ok(Self::Peer { id: trimmed })
    }

    pub fn room(id: impl Into<String>) -> Result<Self, DisclosureError> {
        let trimmed = id.into().trim().to_string();
        if trimmed.is_empty() {
            return Err(DisclosureError::EmptyDestination);
        }
        Ok(Self::Room { id: trimmed })
    }

    pub fn bridge(
        protocol: impl Into<String>,
        target: impl Into<String>,
    ) -> Result<Self, DisclosureError> {
        let protocol = protocol.into().trim().to_string();
        let target = target.into().trim().to_string();
        if protocol.is_empty() || target.is_empty() {
            return Err(DisclosureError::EmptyDestination);
        }
        Ok(Self::Bridge { protocol, target })
    }

    pub fn external(id: impl Into<String>) -> Result<Self, DisclosureError> {
        let trimmed = id.into().trim().to_string();
        if trimmed.is_empty() {
            return Err(DisclosureError::EmptyDestination);
        }
        Ok(Self::External { id: trimmed })
    }
}

impl fmt::Display for Destination {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Peer { id } => write!(f, "peer:{id}"),
            Self::Room { id } => write!(f, "room:{id}"),
            Self::Bridge { protocol, target } => write!(f, "bridge:{protocol}:{target}"),
            Self::External { id } => write!(f, "external:{id}"),
        }
    }
}

/// Fail-closed confidentiality/disclosure policy attached to data records or commits.
///
/// Encryption is a channel property and NEVER implies export permission: even an E2EE peer
/// destination must be explicitly present in `AllowDestinations` before [`Exportable::authorize`]
/// will succeed. Deserialization normalizes empty `AllowDestinations` into `LocalOnly` so
/// `intersect` is strictly idempotent (`p.intersect(&p) == p`) over every representable policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum DisclosurePolicy {
    /// Data must never leave `boundary` (blocks pipes, bridges, cloud teleports, external models).
    LocalOnly { boundary: BoundaryId },
    /// Data may leave `origin` strictly to destinations present in `allowed` (non-empty when constructed or deserialized).
    AllowDestinations {
        origin: BoundaryId,
        allowed: BTreeSet<Destination>,
    },
}

#[derive(Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
enum DisclosurePolicyRaw {
    LocalOnly {
        boundary: BoundaryId,
    },
    AllowDestinations {
        origin: BoundaryId,
        allowed: BTreeSet<Destination>,
    },
}

impl<'de> Deserialize<'de> for DisclosurePolicy {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match DisclosurePolicyRaw::deserialize(deserializer)? {
            DisclosurePolicyRaw::LocalOnly { boundary } => Ok(Self::LocalOnly { boundary }),
            DisclosurePolicyRaw::AllowDestinations { origin, allowed } => {
                if allowed.is_empty() {
                    Ok(Self::LocalOnly { boundary: origin })
                } else {
                    Ok(Self::AllowDestinations { origin, allowed })
                }
            }
        }
    }
}

impl DisclosurePolicy {
    pub fn local_only(boundary: BoundaryId) -> Self {
        Self::LocalOnly { boundary }
    }

    pub fn allow_destinations(
        origin: BoundaryId,
        allowed: impl IntoIterator<Item = Destination>,
    ) -> Self {
        let set: BTreeSet<Destination> = allowed.into_iter().collect();
        if set.is_empty() {
            Self::LocalOnly { boundary: origin }
        } else {
            Self::AllowDestinations {
                origin,
                allowed: set,
            }
        }
    }

    pub fn origin(&self) -> &BoundaryId {
        match self {
            Self::LocalOnly { boundary } => boundary,
            Self::AllowDestinations { origin, .. } => origin,
        }
    }

    pub fn is_local_only(&self) -> bool {
        match self {
            Self::LocalOnly { .. } => true,
            Self::AllowDestinations { allowed, .. } => allowed.is_empty(),
        }
    }

    pub fn allows(&self, destination: &Destination) -> bool {
        match self {
            Self::LocalOnly { .. } => false,
            Self::AllowDestinations { allowed, .. } => allowed.contains(destination),
        }
    }

    /// Strict, **commutative, associative, and idempotent** transitive intersection for derived
    /// content (summaries, joins, pipes).
    ///
    /// - Any `LocalOnly` input forces the result to `LocalOnly`.
    /// - When two policies of the same variant carry distinct boundaries, the lexicographically
    ///   smallest `BoundaryId` is selected as the canonical origin label so
    ///   `a.intersect(&b) == b.intersect(&a)` holds in every arrival order (note: the single
    ///   origin label is a canonical tie-breaker, not a multi-boundary set; permission narrowing
    ///   is exact set intersection).
    pub fn intersect(&self, other: &Self) -> Self {
        let origin = self.origin().min(other.origin()).clone();
        match (self, other) {
            (Self::LocalOnly { .. }, _) | (_, Self::LocalOnly { .. }) => {
                Self::LocalOnly { boundary: origin }
            }
            (
                Self::AllowDestinations {
                    allowed: allowed_a, ..
                },
                Self::AllowDestinations {
                    allowed: allowed_b, ..
                },
            ) => {
                let common: BTreeSet<Destination> =
                    allowed_a.intersection(allowed_b).cloned().collect();
                if common.is_empty() {
                    Self::LocalOnly { boundary: origin }
                } else {
                    Self::AllowDestinations {
                        origin,
                        allowed: common,
                    }
                }
            }
        }
    }

    /// Fold an iterator of input policies into their strictest derived policy.
    /// An empty iterator fails closed to `LocalOnly { boundary: fallback_boundary }`.
    pub fn intersect_all<'a>(
        fallback_boundary: BoundaryId,
        policies: impl IntoIterator<Item = &'a Self>,
    ) -> Self {
        let mut iter = policies.into_iter();
        let Some(first) = iter.next() else {
            return Self::LocalOnly {
                boundary: fallback_boundary,
            };
        };
        iter.fold(first.clone(), |acc, next| acc.intersect(next))
    }

    fn check_destination(&self, destination: &Destination) -> Result<BoundaryId, DisclosureDenied> {
        match self {
            Self::LocalOnly { boundary } => Err(DisclosureDenied::LocalOnly {
                boundary: boundary.clone(),
                destination: destination.clone(),
            }),
            Self::AllowDestinations { origin, allowed } => {
                if allowed.contains(destination) {
                    Ok(origin.clone())
                } else {
                    Err(DisclosureDenied::DestinationNotAllowed {
                        origin: origin.clone(),
                        destination: destination.clone(),
                    })
                }
            }
        }
    }
}

/// Implemented by domain records (envelopes, blobs, documents) that carry their own
/// authoritative [`DisclosurePolicy`]. Ensures [`Exportable::authorize`] always checks the
/// payload's own policy rather than an unrelated caller-supplied policy.
pub trait Disclosed {
    fn disclosure(&self) -> &DisclosurePolicy;
}

/// Policy-labeled wrapper for raw bytes or plain values that do not embed a [`DisclosurePolicy`]
/// field directly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Labeled<T> {
    policy: DisclosurePolicy,
    value: T,
}

impl<T> Labeled<T> {
    pub fn new(policy: DisclosurePolicy, value: T) -> Self {
        Self { policy, value }
    }

    /// Constructs a derived labeled value whose policy is the strict intersection of all `inputs`.
    pub fn derived<'a>(
        fallback_boundary: BoundaryId,
        inputs: impl IntoIterator<Item = &'a DisclosurePolicy>,
        value: T,
    ) -> Self {
        Self {
            policy: DisclosurePolicy::intersect_all(fallback_boundary, inputs),
            value,
        }
    }

    pub fn value(&self) -> &T {
        &self.value
    }

    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T> Disclosed for Labeled<T> {
    fn disclosure(&self) -> &DisclosurePolicy {
        &self.policy
    }
}

/// Compile-time proof token that `value` (which implements [`Disclosed`]) passed its OWN
/// [`DisclosurePolicy`] check for `destination`.
///
/// No unrestricted `.map()` is exposed—preventing callers from swapping a `LocalOnly` payload into
/// an already-approved token.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Exportable<T> {
    origin: BoundaryId,
    destination: Destination,
    value: T,
}

impl<T: Disclosed> Exportable<T> {
    /// Checks `value.disclosure()` against `destination` and mints an [`Exportable<T>`] strictly
    /// when allowed.
    pub fn authorize(value: T, destination: &Destination) -> Result<Self, DisclosureDenied> {
        let origin = value.disclosure().check_destination(destination)?;
        Ok(Self {
            origin,
            destination: destination.clone(),
            value,
        })
    }
}

impl<T> Exportable<T> {
    pub fn origin(&self) -> &BoundaryId {
        &self.origin
    }

    pub fn destination(&self) -> &Destination {
        &self.destination
    }

    pub fn value(&self) -> &T {
        &self.value
    }

    pub fn into_inner(self) -> T {
        self.value
    }
}

impl<T> AsRef<T> for Exportable<T> {
    fn as_ref(&self) -> &T {
        &self.value
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn local_only_refuses_all_exports_and_dominates_intersection() {
        let hub_a = BoundaryId::new("hub:a").unwrap();
        let peer_b = Destination::peer("hub:b").unwrap();
        let room_x = Destination::room("room:x").unwrap();

        let local = DisclosurePolicy::local_only(hub_a.clone());
        let shared = DisclosurePolicy::allow_destinations(
            hub_a.clone(),
            [peer_b.clone(), room_x.clone()],
        );

        assert!(local.is_local_only());
        assert!(matches!(
            Exportable::authorize(Labeled::new(local.clone(), "secret"), &peer_b),
            Err(DisclosureDenied::LocalOnly { .. })
        ));

        let derived = Labeled::derived(hub_a, [&shared, &local], "summary");
        assert!(derived.disclosure().is_local_only());
        assert!(Exportable::authorize(derived, &peer_b).is_err());
    }

    #[test]
    fn allowlist_permits_only_listed_destinations_and_intersects_tightly() {
        let hub_a = BoundaryId::new("hub:a").unwrap();
        let peer_b = Destination::peer("hub:b").unwrap();
        let peer_c = Destination::peer("hub:c").unwrap();
        let slack = Destination::bridge("slack", "C123").unwrap();

        let p1 = DisclosurePolicy::allow_destinations(
            hub_a.clone(),
            [peer_b.clone(), peer_c.clone()],
        );
        let p2 = DisclosurePolicy::allow_destinations(
            hub_a.clone(),
            [peer_c.clone(), slack.clone()],
        );

        let common = p1.intersect(&p2);
        assert!(!common.allows(&peer_b));
        assert!(common.allows(&peer_c));
        assert!(!common.allows(&slack));

        let exported = Exportable::authorize(Labeled::new(common.clone(), "ok-payload"), &peer_c)
            .unwrap();
        assert_eq!(exported.destination(), &peer_c);
        assert_eq!(exported.into_inner().into_inner(), "ok-payload");

        assert!(matches!(
            Exportable::authorize(Labeled::new(common, "nope"), &slack),
            Err(DisclosureDenied::DestinationNotAllowed { .. })
        ));
    }

    #[test]
    fn empty_allowlist_and_empty_intersect_all_fail_closed() {
        let hub_a = BoundaryId::new("hub:a").unwrap();
        let peer_b = Destination::peer("hub:b").unwrap();

        let empty = DisclosurePolicy::allow_destinations(hub_a.clone(), []);
        assert!(empty.is_local_only());
        assert!(Exportable::authorize(Labeled::new(empty, "nope"), &peer_b).is_err());

        let none = DisclosurePolicy::intersect_all(hub_a.clone(), []);
        assert!(none.is_local_only());

        // Algebraic lattice laws: commutativity, associativity, idempotence across distinct boundaries.
        let hub_b = BoundaryId::new("hub:b").unwrap();
        let hub_c = BoundaryId::new("hub:c").unwrap();
        let d1 = Destination::peer("hub:p1").unwrap();
        let d2 = Destination::peer("hub:p2").unwrap();
        let policies = [
            DisclosurePolicy::local_only(hub_a.clone()),
            DisclosurePolicy::local_only(hub_b.clone()),
            DisclosurePolicy::allow_destinations(hub_c.clone(), [d1.clone(), d2.clone()]),
            DisclosurePolicy::allow_destinations(hub_b, [d2]),
            DisclosurePolicy::allow_destinations(hub_a, [d1]),
        ];
        for p in &policies {
            assert_eq!(p.intersect(p), *p, "idempotence");
            for q in &policies {
                assert_eq!(p.intersect(q), q.intersect(p), "commutativity");
                for r in &policies {
                    assert_eq!(
                        p.intersect(q).intersect(r),
                        p.intersect(&q.intersect(r)),
                        "associativity"
                    );
                }
            }
        }

        // Deserialized empty AllowDestinations normalizes to LocalOnly, preserving idempotence.
        let deserialized: DisclosurePolicy = serde_json::from_str(
            r#"{"mode":"allow_destinations","origin":"hub:local","allowed":[]}"#,
        )
        .unwrap();
        assert_eq!(
            deserialized,
            DisclosurePolicy::local_only(BoundaryId::new("hub:local").unwrap())
        );
        assert_eq!(deserialized.intersect(&deserialized), deserialized);

        // Deserializing empty/whitespace BoundaryId or Destination fails closed.
        assert!(serde_json::from_str::<BoundaryId>(r#""   ""#).is_err());
        assert!(serde_json::from_str::<Destination>(r#"{"kind":"peer","id":"  "}"#).is_err());
        assert!(
            serde_json::from_str::<Destination>(r#"{"kind":"bridge","protocol":"slack","target":""}"#)
                .is_err()
        );
        let trimmed: BoundaryId = serde_json::from_str(r#""  hub:trimmed  ""#).unwrap();
        assert_eq!(trimmed.as_str(), "hub:trimmed");
    }
}
