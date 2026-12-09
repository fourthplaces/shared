//! Fail-closed, HMAC-SHA256 signed wire identity stamped by a trusted host reverse proxy
//! onto opted-in shared surfaces (`X-Fourthplaces-Principal`).
//!
//! Security invariants:
//! - Pure synchronous RFC 2104 HMAC-SHA256 over `sha2::Sha256` (zero extra crypto crates).
//! - Constant-time MAC verification happens BEFORE JSON deserialization.
//! - Every token is bound to a single `surface_id` (prevents cross-surface replay) and bounded
//!   by an explicit `issued_at_ms` + `max_age_ms` replay window.
//! - Standalone apps call [`proxy_secret_from_env`]: when `FOURTHPLACES_PROXY_SECRET` is unset,
//!   they MUST ignore any inbound `X-Fourthplaces-Principal` header completely (fail closed).

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use crate::secret::{constant_time_eq, NonEmptySecret};

/// Canonical HTTP/WebSocket request header carrying a signed [`ProxyPrincipal`].
pub const PROXY_IDENTITY_HEADER: &str = "x-fourthplaces-principal";

/// Per-launch CSPRNG shared secret injected by a host strictly into managed, opted-in child apps.
pub const PROXY_SECRET_ENV: &str = "FOURTHPLACES_PROXY_SECRET";

/// Current wire schema version for [`ProxyPrincipal`].
pub const PROXY_IDENTITY_VERSION: u8 = 1;

/// Default replay window (60 seconds) for verified proxy identity headers.
pub const DEFAULT_PROXY_IDENTITY_MAX_AGE_MS: u64 = 60_000;

/// Maximum tolerated forward clock skew (5 seconds).
const MAX_CLOCK_SKEW_MS: u64 = 5_000;

/// Domain-free authorization role carried across a trusted host proxy into a shared surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProxyRole {
    /// Local host owner or Co-Host device (full ownership inside the surface).
    Owner,
    /// Invited human teammate (can co-edit shared surfaces, cannot override owner hard locks).
    Collaborator,
    /// Read-only observer inside the surface.
    Viewer,
    /// Delegated AI agent acting on behalf of a human principal (`on_behalf_of`).
    Agent,
}

/// Verified principal identity stamped onto HTTP/WS requests proxied to a shared surface.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProxyPrincipal {
    pub v: u8,
    pub principal_id: String,
    pub label: String,
    pub role: ProxyRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub palette_slot: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    pub surface_id: String,
    pub issued_at_ms: u64,
}

impl ProxyPrincipal {
    pub fn new(
        principal_id: impl Into<String>,
        label: impl Into<String>,
        role: ProxyRole,
        surface_id: impl Into<String>,
        issued_at_ms: u64,
    ) -> Self {
        Self {
            v: PROXY_IDENTITY_VERSION,
            principal_id: principal_id.into(),
            label: label.into(),
            role,
            palette_slot: None,
            on_behalf_of: None,
            surface_id: surface_id.into(),
            issued_at_ms,
        }
    }

    pub fn with_palette_slot(mut self, slot: u8) -> Self {
        self.palette_slot = Some(slot);
        self
    }

    pub fn with_on_behalf_of(mut self, parent_grant_id: impl Into<String>) -> Self {
        let trimmed = parent_grant_id.into().trim().to_string();
        if !trimmed.is_empty() {
            self.on_behalf_of = Some(trimmed);
        }
        self
    }
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum ProxyIdentityError {
    #[error("malformed proxy identity header")]
    MalformedHeader,
    #[error("invalid base64url payload in proxy identity header")]
    InvalidBase64,
    #[error("invalid JSON payload in proxy identity header")]
    InvalidJson,
    #[error("unsupported proxy identity version: {0}")]
    UnsupportedVersion(u8),
    #[error("principal_id must not be empty")]
    EmptyPrincipalId,
    #[error("surface_id must not be empty")]
    EmptySurfaceId,
    #[error("proxy identity signature mismatch")]
    SignatureMismatch,
    #[error("proxy identity surface mismatch: expected `{expected}`, got `{actual}`")]
    SurfaceMismatch { expected: String, actual: String },
    #[error("proxy identity expired (issued_at_ms={issued_at_ms}, now_ms={now_ms})")]
    Expired { issued_at_ms: u64, now_ms: u64 },
    #[error("proxy identity timestamp is in the future (issued_at_ms={issued_at_ms}, now_ms={now_ms})")]
    FutureTimestamp { issued_at_ms: u64, now_ms: u64 },
}

/// Reads `FOURTHPLACES_PROXY_SECRET` from the process environment.
/// Returns `None` when unset or blank (standalone apps MUST ignore proxy identity headers).
pub fn proxy_secret_from_env() -> Option<NonEmptySecret> {
    std::env::var(PROXY_SECRET_ENV)
        .ok()
        .and_then(|raw| NonEmptySecret::new(raw).ok())
}

/// Derives an isolated per-target subkey (e.g. `scope = "port:8651"`) from a host's master secret
/// via HMAC-SHA256 so a compromised managed app can never forge `ProxyPrincipal` headers for any
/// other app running on the same machine.
pub fn derive_scoped_proxy_secret(master: &NonEmptySecret, scope: &str) -> NonEmptySecret {
    let derived_hex = hmac_sha256_hex(master, format!("fourthplaces-proxy-subkey-v1:{scope}").as_bytes());
    // HMAC-SHA256 hex is always 64 lowercase ASCII hex characters (never empty).
    NonEmptySecret::new(derived_hex).unwrap_or_else(|_err| master.clone())
}

/// Pure RFC 2104 HMAC-SHA256 lowercase hex digest using `sha2::Sha256`.
pub fn hmac_sha256_hex(secret: &NonEmptySecret, message: &[u8]) -> String {
    const BLOCK_LEN: usize = 64;
    let key_bytes = secret.as_str().as_bytes();
    let mut key_block = [0u8; BLOCK_LEN];
    if key_bytes.len() > BLOCK_LEN {
        let hashed = Sha256::digest(key_bytes);
        for (dst, src) in key_block.iter_mut().zip(hashed.iter()) {
            *dst = *src;
        }
    } else {
        for (dst, src) in key_block.iter_mut().zip(key_bytes.iter()) {
            *dst = *src;
        }
    }

    let mut o_key_pad = [0x5cu8; BLOCK_LEN];
    let mut i_key_pad = [0x36u8; BLOCK_LEN];
    for (o, k) in o_key_pad.iter_mut().zip(key_block.iter()) {
        *o ^= *k;
    }
    for (i, k) in i_key_pad.iter_mut().zip(key_block.iter()) {
        *i ^= *k;
    }

    let mut inner = Sha256::new();
    inner.update(i_key_pad);
    inner.update(message);
    let inner_hash = inner.finalize();

    let mut outer = Sha256::new();
    outer.update(o_key_pad);
    outer.update(inner_hash);
    let digest = outer.finalize();

    encode_hex_lower(&digest)
}

/// Signs a [`ProxyPrincipal`] into a pure-ASCII header value: `v1.<base64url(json)>.<hmac_hex>`.
pub fn sign_proxy_identity(
    secret: &NonEmptySecret,
    principal: &ProxyPrincipal,
) -> Result<String, ProxyIdentityError> {
    if principal.v != PROXY_IDENTITY_VERSION {
        return Err(ProxyIdentityError::UnsupportedVersion(principal.v));
    }
    if principal.principal_id.trim().is_empty() {
        return Err(ProxyIdentityError::EmptyPrincipalId);
    }
    if principal.surface_id.trim().is_empty() {
        return Err(ProxyIdentityError::EmptySurfaceId);
    }
    let json = serde_json::to_vec(principal).map_err(|_err| ProxyIdentityError::InvalidJson)?;
    let payload_b64 = base64url_encode(&json);
    let signing_input = format!("v1.{payload_b64}");
    let mac = hmac_sha256_hex(secret, signing_input.as_bytes());
    Ok(format!("{signing_input}.{mac}"))
}

/// Verifies an inbound `X-Fourthplaces-Principal` header fail-closed.
///
/// Checks the constant-time HMAC-SHA256 signature BEFORE parsing JSON, enforces schema version,
/// optional surface binding, and `[now_ms - max_age_ms, now_ms + 5000ms]` replay bounds.
pub fn verify_proxy_identity(
    secret: &NonEmptySecret,
    header_value: &str,
    expected_surface_id: Option<&str>,
    now_ms: u64,
    max_age_ms: u64,
) -> Result<ProxyPrincipal, ProxyIdentityError> {
    let trimmed = header_value.trim();
    let mut parts = trimmed.split('.');
    let version = parts.next().ok_or(ProxyIdentityError::MalformedHeader)?;
    let payload_b64 = parts.next().ok_or(ProxyIdentityError::MalformedHeader)?;
    let presented_mac = parts.next().ok_or(ProxyIdentityError::MalformedHeader)?;
    if parts.next().is_some() || version != "v1" || payload_b64.is_empty() || presented_mac.len() != 64
    {
        return Err(ProxyIdentityError::MalformedHeader);
    }

    let signing_input = format!("{version}.{payload_b64}");
    let expected_mac = hmac_sha256_hex(secret, signing_input.as_bytes());
    if !constant_time_eq(expected_mac.as_bytes(), presented_mac.as_bytes()) {
        return Err(ProxyIdentityError::SignatureMismatch);
    }

    let payload_bytes = base64url_decode(payload_b64)?;
    let principal: ProxyPrincipal =
        serde_json::from_slice(&payload_bytes).map_err(|_err| ProxyIdentityError::InvalidJson)?;

    if principal.v != PROXY_IDENTITY_VERSION {
        return Err(ProxyIdentityError::UnsupportedVersion(principal.v));
    }
    if principal.principal_id.trim().is_empty() {
        return Err(ProxyIdentityError::EmptyPrincipalId);
    }
    if principal.surface_id.trim().is_empty() {
        return Err(ProxyIdentityError::EmptySurfaceId);
    }
    if let Some(expected_sid) = expected_surface_id {
        if principal.surface_id != expected_sid {
            return Err(ProxyIdentityError::SurfaceMismatch {
                expected: expected_sid.to_string(),
                actual: principal.surface_id,
            });
        }
    }
    if principal.issued_at_ms > now_ms.saturating_add(MAX_CLOCK_SKEW_MS) {
        return Err(ProxyIdentityError::FutureTimestamp {
            issued_at_ms: principal.issued_at_ms,
            now_ms,
        });
    }
    if now_ms.saturating_sub(principal.issued_at_ms) > max_age_ms {
        return Err(ProxyIdentityError::Expired {
            issued_at_ms: principal.issued_at_ms,
            now_ms,
        });
    }

    Ok(principal)
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &byte in bytes {
        let hi = usize::from(byte >> 4);
        let lo = usize::from(byte & 0x0f);
        if let (Some(&c1), Some(&c2)) = (HEX.get(hi), HEX.get(lo)) {
            out.push(char::from(c1));
            out.push(char::from(c2));
        }
    }
    out
}

const B64URL_ALPHA: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64url_encode(input: &[u8]) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = u32::from(chunk.first().copied().unwrap_or(0));
        let b1 = u32::from(chunk.get(1).copied().unwrap_or(0));
        let b2 = u32::from(chunk.get(2).copied().unwrap_or(0));
        let triple = (b0 << 16) | (b1 << 8) | b2;

        let i0 = ((triple >> 18) & 0x3f) as usize;
        let i1 = ((triple >> 12) & 0x3f) as usize;
        let i2 = ((triple >> 6) & 0x3f) as usize;
        let i3 = (triple & 0x3f) as usize;

        if let Some(&c) = B64URL_ALPHA.get(i0) {
            out.push(char::from(c));
        }
        if let Some(&c) = B64URL_ALPHA.get(i1) {
            out.push(char::from(c));
        }
        if chunk.len() >= 2 {
            if let Some(&c) = B64URL_ALPHA.get(i2) {
                out.push(char::from(c));
            }
        }
        if chunk.len() == 3 {
            if let Some(&c) = B64URL_ALPHA.get(i3) {
                out.push(char::from(c));
            }
        }
    }
    out
}

fn b64url_val(byte: u8) -> Option<u8> {
    match byte {
        b'A'..=b'Z' => Some(byte - b'A'),
        b'a'..=b'z' => Some(byte - b'a' + 26),
        b'0'..=b'9' => Some(byte - b'0' + 52),
        b'-' => Some(62),
        b'_' => Some(63),
        _ => None,
    }
}

fn base64url_decode(input: &str) -> Result<Vec<u8>, ProxyIdentityError> {
    let bytes = input.as_bytes();
    if bytes.len() % 4 == 1 {
        return Err(ProxyIdentityError::InvalidBase64);
    }
    let mut out = Vec::with_capacity((bytes.len() / 4) * 3 + 2);
    for chunk in bytes.chunks(4) {
        let mut vals = [0u8; 4];
        for (dst, &src) in vals.iter_mut().zip(chunk.iter()) {
            *dst = b64url_val(src).ok_or(ProxyIdentityError::InvalidBase64)?;
        }
        let n0 = u32::from(vals[0]);
        let n1 = u32::from(vals[1]);
        let n2 = u32::from(vals[2]);
        let n3 = u32::from(vals[3]);

        let triple = (n0 << 18) | (n1 << 12) | (n2 << 6) | n3;
        out.push(((triple >> 16) & 0xff) as u8);
        if chunk.len() >= 3 {
            out.push(((triple >> 8) & 0xff) as u8);
        }
        if chunk.len() == 4 {
            out.push((triple & 0xff) as u8);
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_secret(s: &str) -> NonEmptySecret {
        let Ok(sec) = NonEmptySecret::new(s) else {
            panic!("valid secret");
        };
        sec
    }

    #[test]
    fn rfc4231_hmac_sha256_test_vector_matches() {
        // RFC 4231 Test Case 2: Key = "Jefe", Data = "what do ya want for nothing?"
        let key = test_secret("Jefe");
        let mac = hmac_sha256_hex(&key, b"what do ya want for nothing?");
        assert_eq!(
            mac,
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );
    }

    #[test]
    fn sign_and_verify_roundtrips_and_enforces_tamper_surface_and_replay_bounds() {
        let secret = test_secret("hub-launch-secret-0123456789abcdef");
        let other_secret = test_secret("different-launch-secret-fedcba987654");

        let principal = ProxyPrincipal::new(
            "grant:g_alex",
            "Alex",
            ProxyRole::Collaborator,
            "surf_dotwork_1",
            1_700_000_000_000,
        )
        .with_palette_slot(2)
        .with_on_behalf_of("g_alex");

        let Ok(header) = sign_proxy_identity(&secret, &principal) else {
            panic!("expected sign to succeed");
        };
        assert!(header.is_ascii());

        let Ok(verified) = verify_proxy_identity(
            &secret,
            &header,
            Some("surf_dotwork_1"),
            1_700_000_010_000,
            DEFAULT_PROXY_IDENTITY_MAX_AGE_MS,
        ) else {
            panic!("expected verify to succeed");
        };
        assert_eq!(verified, principal);

        // Wrong secret fails with SignatureMismatch.
        assert_eq!(
            verify_proxy_identity(
                &other_secret,
                &header,
                Some("surf_dotwork_1"),
                1_700_000_010_000,
                DEFAULT_PROXY_IDENTITY_MAX_AGE_MS,
            ),
            Err(ProxyIdentityError::SignatureMismatch)
        );

        // Tampered payload fails with SignatureMismatch before JSON parsing.
        let tampered = header.replacen("v1.", "v1.A", 1);
        assert_eq!(
            verify_proxy_identity(
                &secret,
                &tampered,
                Some("surf_dotwork_1"),
                1_700_000_010_000,
                DEFAULT_PROXY_IDENTITY_MAX_AGE_MS,
            ),
            Err(ProxyIdentityError::SignatureMismatch)
        );

        // Cross-surface replay fails with SurfaceMismatch.
        assert!(matches!(
            verify_proxy_identity(
                &secret,
                &header,
                Some("surf_other"),
                1_700_000_010_000,
                DEFAULT_PROXY_IDENTITY_MAX_AGE_MS,
            ),
            Err(ProxyIdentityError::SurfaceMismatch { .. })
        ));

        // Expired token fails with Expired.
        assert!(matches!(
            verify_proxy_identity(
                &secret,
                &header,
                Some("surf_dotwork_1"),
                1_700_000_090_000,
                DEFAULT_PROXY_IDENTITY_MAX_AGE_MS,
            ),
            Err(ProxyIdentityError::Expired { .. })
        ));

        // Far-future timestamp fails with FutureTimestamp.
        assert!(matches!(
            verify_proxy_identity(
                &secret,
                &header,
                Some("surf_dotwork_1"),
                1_699_999_900_000,
                DEFAULT_PROXY_IDENTITY_MAX_AGE_MS,
            ),
            Err(ProxyIdentityError::FutureTimestamp { .. })
        ));
    }
}
