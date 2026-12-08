//! Localhost and remote-enabled HTTP/WebSocket threat-model guard:
//! - DNS rebinding protection (`Host` allowlist; missing `Host` rejected in remote mode).
//! - Cross-origin WebSocket hijack protection (`Origin` allowlist).
//! - Type-enforced bearer requirement: `GuardMode::RemoteEnabled` cannot exist without a
//!   `NonEmptySecret` (eliminates optional-token remote footguns).
//! - Strictly header-based `Authorization: Bearer ...` (never `?token=` URL query leaks).

use thiserror::Error;

use crate::secret::NonEmptySecret;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum GuardError {
    #[error("missing Host header")]
    MissingHost,
    #[error("disallowed Host header `{0}`")]
    DisallowedHost(String),
    #[error("disallowed Origin header `{0}`")]
    DisallowedOrigin(String),
    #[error("unauthorized: missing or invalid bearer token")]
    Unauthorized,
}

/// Type-enforced authentication policy for [`LocalhostGuard`].
/// Remote-enabled mode structurally requires a [`NonEmptySecret`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardMode {
    LocalOnly {
        bearer: Option<NonEmptySecret>,
    },
    RemoteEnabled {
        bearer: NonEmptySecret,
    },
}

/// Validates HTTP `Host`, HTTP/WS `Origin`, and `Authorization: Bearer` headers.
#[derive(Debug, Clone)]
pub struct LocalhostGuard {
    mode: GuardMode,
    allowed_hosts: Vec<String>,
    allowed_origins: Vec<String>,
}

impl LocalhostGuard {
    /// Creates a loopback-only guard allowing `127.0.0.1`, `localhost`, `[::1]`, `*.localhost`,
    /// and native Tauri desktop webview origins.
    pub fn local_only(bearer: Option<NonEmptySecret>) -> Self {
        Self::new(GuardMode::LocalOnly { bearer })
    }

    /// Creates a remote-enabled guard where a non-empty bearer token and valid `Host` header
    /// are strictly required.
    pub fn remote_enabled(bearer: NonEmptySecret) -> Self {
        Self::new(GuardMode::RemoteEnabled { bearer })
    }

    pub fn new(mode: GuardMode) -> Self {
        Self {
            mode,
            allowed_hosts: vec![
                "127.0.0.1".to_string(),
                "localhost".to_string(),
                "[::1]".to_string(),
            ],
            allowed_origins: vec![
                "tauri://localhost".to_string(),
                "https://tauri.localhost".to_string(),
            ],
        }
    }

    pub fn allow_host(mut self, host: impl Into<String>) -> Self {
        let trimmed = host.into().trim().to_ascii_lowercase();
        if !trimmed.is_empty() && !self.allowed_hosts.contains(&trimmed) {
            self.allowed_hosts.push(trimmed);
        }
        self
    }

    pub fn allow_origin(mut self, origin: impl Into<String>) -> Self {
        let trimmed = origin.into().trim().to_string();
        if !trimmed.is_empty() && !self.allowed_origins.iter().any(|o| o.eq_ignore_ascii_case(&trimmed)) {
            self.allowed_origins.push(trimmed);
        }
        self
    }

    pub fn mode(&self) -> &GuardMode {
        &self.mode
    }

    pub fn is_remote_enabled(&self) -> bool {
        matches!(self.mode, GuardMode::RemoteEnabled { .. })
    }

    /// Rejects DNS rebinding by validating the HTTP `Host` header against the allowlist.
    /// In `RemoteEnabled` mode, a missing `Host` header is also rejected.
    pub fn validate_host(&self, host_header: Option<&str>) -> Result<(), GuardError> {
        let Some(raw) = host_header.map(str::trim).filter(|s| !s.is_empty()) else {
            return if self.is_remote_enabled() {
                Err(GuardError::MissingHost)
            } else {
                Ok(())
            };
        };
        let host_only = strip_port_and_dot(raw);
        if self.host_is_allowed(&host_only) {
            Ok(())
        } else {
            Err(GuardError::DisallowedHost(raw.to_string()))
        }
    }

    /// Blocks cross-origin browser tab requests and WebSocket hijacks.
    /// Non-browser clients (CLI, MCP, native apps) omit `Origin` and authenticate via bearer.
    pub fn validate_origin(&self, origin_header: Option<&str>) -> Result<(), GuardError> {
        let Some(origin) = origin_header.map(str::trim).filter(|s| !s.is_empty()) else {
            return Ok(());
        };
        if self
            .allowed_origins
            .iter()
            .any(|allowed| origin.eq_ignore_ascii_case(allowed))
        {
            return Ok(());
        }
        let rest = origin
            .strip_prefix("http://")
            .or_else(|| origin.strip_prefix("https://"));
        let Some(authority) = rest.and_then(|r| r.split('/').next()).filter(|a| !a.is_empty()) else {
            return Err(GuardError::DisallowedOrigin(origin.to_string()));
        };
        let host_only = strip_port_and_dot(authority);
        if self.host_is_allowed(&host_only) {
            Ok(())
        } else {
            Err(GuardError::DisallowedOrigin(origin.to_string()))
        }
    }

    /// Extracts the `Authorization: Bearer <token>` value (strictly header-only; no query params).
    pub fn extract_bearer(auth_header: Option<&str>) -> Option<&str> {
        let raw = auth_header?.trim();
        raw.strip_prefix("Bearer ")
            .or_else(|| raw.strip_prefix("bearer "))
            .map(str::trim)
            .filter(|t| !t.is_empty())
    }

    /// Verifies the `Authorization: Bearer <token>` header against this guard's configured secret.
    pub fn verify_bearer(&self, auth_header: Option<&str>) -> Result<(), GuardError> {
        let expected = match &self.mode {
            GuardMode::LocalOnly { bearer: None } => return Ok(()),
            GuardMode::LocalOnly { bearer: Some(s) } | GuardMode::RemoteEnabled { bearer: s } => s,
        };
        match Self::extract_bearer(auth_header) {
            Some(tok) if expected.matches(tok) => Ok(()),
            _ => Err(GuardError::Unauthorized),
        }
    }

    fn host_is_allowed(&self, host_only: &str) -> bool {
        self.allowed_hosts
            .iter()
            .any(|allowed| allowed.eq_ignore_ascii_case(host_only))
            || host_only.ends_with(".localhost")
    }
}

fn strip_port_and_dot(raw: &str) -> String {
    if raw.starts_with('[') {
        raw.find(']')
            .and_then(|i| raw.get(..=i))
            .unwrap_or(raw)
            .to_ascii_lowercase()
    } else {
        raw.split(':')
            .next()
            .unwrap_or(raw)
            .trim_end_matches('.')
            .to_ascii_lowercase()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_mode_rejects_missing_host_and_requires_bearer() {
        let Ok(secret) = NonEmptySecret::new("tok-abc") else {
            panic!("valid secret");
        };
        let guard = LocalhostGuard::remote_enabled(secret).allow_host("studio.ts.net");
        assert_eq!(guard.validate_host(None), Err(GuardError::MissingHost));
        assert!(guard.validate_host(Some("127.0.0.1:4789")).is_ok());
        assert!(guard.validate_host(Some("studio.ts.net:443")).is_ok());
        assert!(matches!(
            guard.validate_host(Some("evil.example.com")),
            Err(GuardError::DisallowedHost(_))
        ));
        assert_eq!(guard.verify_bearer(None), Err(GuardError::Unauthorized));
        assert_eq!(
            guard.verify_bearer(Some("Bearer wrong")),
            Err(GuardError::Unauthorized)
        );
        assert!(guard.verify_bearer(Some("Bearer tok-abc")).is_ok());
    }

    #[test]
    fn origin_allows_loopback_and_tauri_and_blocks_arbitrary_sites() {
        let guard = LocalhostGuard::local_only(None);
        assert!(guard.validate_origin(None).is_ok());
        assert!(guard.validate_origin(Some("http://127.0.0.1:4790")).is_ok());
        assert!(guard.validate_origin(Some("http://localhost:1430")).is_ok());
        assert!(guard.validate_origin(Some("tauri://localhost")).is_ok());
        assert!(guard.validate_origin(Some("https://tauri.localhost")).is_ok());
        assert!(guard.validate_origin(Some("http://app.localhost:3000")).is_ok());
        assert!(matches!(
            guard.validate_origin(Some("https://evil.com")),
            Err(GuardError::DisallowedOrigin(_))
        ));
        assert!(matches!(
            guard.validate_origin(Some("https://127.0.0.1.evil.com")),
            Err(GuardError::DisallowedOrigin(_))
        ));
    }
}
