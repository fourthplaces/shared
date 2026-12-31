//! Constant-time secret handling, SHA-256 hashing, and fail-closed OS CSPRNG token generation.

use std::fmt;

use sha2::{Digest, Sha256};
use thiserror::Error;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SecretError {
    #[error("secret must not be empty")]
    Empty,
    #[error("OS CSPRNG unavailable: {0}")]
    EntropyUnavailable(String),
}

/// A validated, non-empty secret string whose `Debug` output is always redacted and whose
/// comparison (`==` and [`Self::matches`]) runs in constant time.
#[derive(Clone, Eq)]
pub struct NonEmptySecret(String);

impl PartialEq for NonEmptySecret {
    fn eq(&self, other: &Self) -> bool {
        constant_time_eq(self.0.as_bytes(), other.0.as_bytes())
    }
}

impl NonEmptySecret {
    pub fn new(raw: impl Into<String>) -> Result<Self, SecretError> {
        let trimmed = raw.into().trim().to_string();
        if trimmed.is_empty() {
            return Err(SecretError::Empty);
        }
        Ok(Self(trimmed))
    }

    pub fn matches(&self, presented: &str) -> bool {
        constant_time_eq(self.0.as_bytes(), presented.trim().as_bytes())
    }

    pub fn sha256_hex(&self) -> String {
        sha256_hex(&self.0)
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for NonEmptySecret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("NonEmptySecret([REDACTED])")
    }
}

/// Constant-time byte slice comparison (no short-circuit timing side channel on content).
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hex_nibble(n: u8) -> char {
    match n & 0x0f {
        0..=9 => char::from(b'0' + (n & 0x0f)),
        v => char::from(b'a' + (v - 10)),
    }
}

fn push_hex_byte(out: &mut String, byte: u8) {
    out.push(hex_nibble(byte >> 4));
    out.push(hex_nibble(byte));
}

/// Lowercase hex-encoded SHA-256 digest.
pub fn sha256_hex(input: &str) -> String {
    let digest = Sha256::digest(input.as_bytes());
    let mut out = String::with_capacity(digest.len() * 2);
    for byte in digest {
        push_hex_byte(&mut out, byte);
    }
    out
}

/// Generates `num_bytes` of OS CSPRNG entropy encoded as lowercase hex (prefixed with `prefix`).
/// Fails closed if OS randomness is unavailable — never falls back to timestamps, PIDs, or addresses.
pub fn random_hex_token(prefix: &str, num_bytes: usize) -> Result<String, SecretError> {
    if num_bytes == 0 {
        return Err(SecretError::Empty);
    }
    let mut buf = vec![0u8; num_bytes];
    getrandom::getrandom(&mut buf).map_err(|e| SecretError::EntropyUnavailable(e.to_string()))?;
    let mut out = String::with_capacity(prefix.len() + num_bytes * 2);
    out.push_str(prefix);
    for byte in buf {
        push_hex_byte(&mut out, byte);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_rejects_empty_redacts_debug_and_matches_constant_time() {
        assert_eq!(NonEmptySecret::new("   "), Err(SecretError::Empty));
        let Ok(s) = NonEmptySecret::new("  super-secret  ") else {
            panic!("expected valid secret");
        };
        assert_eq!(format!("{s:?}"), "NonEmptySecret([REDACTED])");
        assert!(s.matches("super-secret"));
        assert!(s.matches("  super-secret "));
        assert!(!s.matches("super-secrex"));
        assert!(!s.matches("short"));
    }

    #[test]
    fn random_hex_token_is_high_entropy_and_distinct() {
        let Ok(t1) = random_hex_token("rtok_", 24) else {
            panic!("expected token");
        };
        let Ok(t2) = random_hex_token("rtok_", 24) else {
            panic!("expected token");
        };
        assert!(t1.starts_with("rtok_"));
        assert_eq!(t1.len(), "rtok_".len() + 48);
        assert_ne!(t1, t2);
    }
}
