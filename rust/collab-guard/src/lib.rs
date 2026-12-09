//! `collab-guard`: minimal, domain-free security, identity, presence, and container-port
//! primitives shared across local-first multiplayer hubs (Mothership, Dotwork, and future
//! Fourthplaces daemons).
//!
//! Default features are 100% pure, synchronous, and zero-`tokio` so pure state machines
//! (`mothership-core`, WASM) can depend on [`FieldPath`], [`LeaseTable`], [`LocalhostGuard`],
//! [`NonEmptySecret`], [`ProxyPrincipal`], [`PresenceSwitchboard`], and [`SurfaceAppMessage`] /
//! [`SurfaceHostMessage`] directly.
//!
//! Enable the `revocation` feature in server crates for the Omono-style compile-time
//! proof-token identity and cascade-revocation chain (`VerifiedGrant` → `Principal::from_grant`
//! → `Principal::delegate`), backed by `tokio::sync::watch`.

mod guard;
#[cfg(feature = "revocation")]
mod identity;
mod lease;
mod presence;
mod proxy_identity;
mod secret;
mod surface_port;

pub use guard::{GuardError, GuardMode, LocalhostGuard};
#[cfg(feature = "revocation")]
pub use identity::{Principal, PrincipalBadge, RevocationSignal, RevocationSwitch, VerifiedGrant};
pub use lease::{FieldLease, FieldPath, LeaseConflict, LeaseError, LeaseTable};
pub use presence::{
    PresenceConfig, PresenceEntry, PresenceError, PresenceStatus, PresenceSweepDiff,
    PresenceSwitchboard, DEFAULT_AWAY_AFTER_MS, DEFAULT_MAX_SESSIONS_PER_PRINCIPAL,
    DEFAULT_PALETTE_SIZE, DEFAULT_SUSPEND_GRACE_MS,
};
pub use proxy_identity::{
    derive_scoped_proxy_secret, hmac_sha256_hex, proxy_secret_from_env, sign_proxy_identity,
    verify_proxy_identity, ProxyIdentityError, ProxyPrincipal, ProxyRole,
    DEFAULT_PROXY_IDENTITY_MAX_AGE_MS, PROXY_IDENTITY_HEADER, PROXY_IDENTITY_VERSION,
    PROXY_SECRET_ENV,
};
pub use secret::{constant_time_eq, random_hex_token, sha256_hex, NonEmptySecret, SecretError};
pub use surface_port::{
    SurfaceAppMessage, SurfaceCoeditCapability, SurfaceHostMessage, SURFACE_PORT_VERSION,
};
