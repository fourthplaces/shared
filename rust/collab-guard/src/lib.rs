//! `collab-guard`: minimal, domain-free security and concurrency primitives shared across
//! local-first multiplayer hubs (Mothership, Dotwork, and future Fourthplaces daemons).
//!
//! Default features are 100% pure, synchronous, and zero-`tokio` so pure state machines
//! (`mothership-core`, WASM) can depend on [`FieldPath`], [`LeaseTable`], [`LocalhostGuard`],
//! and [`NonEmptySecret`] directly.
//!
//! Enable the `revocation` feature in server crates for the Omono-style compile-time
//! proof-token identity and cascade-revocation chain (`VerifiedGrant` → `Principal::from_grant`
//! → `Principal::delegate`), backed by `tokio::sync::watch`.

mod guard;
#[cfg(feature = "revocation")]
mod identity;
mod lease;
mod secret;

pub use guard::{GuardError, GuardMode, LocalhostGuard};
#[cfg(feature = "revocation")]
pub use identity::{Principal, PrincipalBadge, RevocationSignal, RevocationSwitch, VerifiedGrant};
pub use lease::{FieldLease, FieldPath, LeaseConflict, LeaseError, LeaseTable};
pub use secret::{constant_time_eq, random_hex_token, sha256_hex, NonEmptySecret, SecretError};
