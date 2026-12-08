//! Hierarchical `FieldPath` addressing and principal-owned, monotonic-token-fenced `LeaseTable`.
//!
//! Design invariants:
//! - Empty / root (`/`) paths are strictly rejected so no caller can wildcard-lock an entire Hub.
//! - Leases are owned by a `principal_id` (so one person with two browser tabs does not conflict
//!   with themselves), while writes and renewals can verify the monotonic fencing `lease_token`.
//! - Expiry uses caller-supplied **monotonic** milliseconds (`now_mono_ms`), immune to wall-clock
//!   jumps when a laptop wakes from sleep.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical slash-delimited hierarchical path (e.g. `node/n1/pos`, `pc/Card.pc/padding`).
/// Two non-empty paths conflict iff one is a prefix of the other.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct FieldPath(pub Vec<String>);

impl FieldPath {
    pub fn new(segments: Vec<String>) -> Self {
        Self(segments.into_iter().filter(|s| !s.is_empty()).collect())
    }

    pub fn parse(raw: &str) -> Self {
        Self::new(raw.split('/').map(str::to_string).collect())
    }

    /// Parses a path and rejects empty / root (`/`) paths.
    pub fn parse_non_empty(raw: &str) -> Result<Self, LeaseError> {
        let fp = Self::parse(raw);
        if fp.is_empty() {
            return Err(LeaseError::EmptyPath);
        }
        Ok(fp)
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn display(&self) -> String {
        self.0.join("/")
    }

    /// Returns `true` iff both paths are non-empty and `self` is equal to or an ancestor of `other`.
    pub fn is_prefix_of(&self, other: &FieldPath) -> bool {
        if self.0.is_empty() || other.0.is_empty() || self.0.len() > other.0.len() {
            return false;
        }
        self.0.iter().zip(other.0.iter()).all(|(a, b)| a == b)
    }

    /// Two paths conflict iff both are non-empty and one is a prefix of the other.
    pub fn conflicts_with(&self, other: &FieldPath) -> bool {
        self.is_prefix_of(other) || other.is_prefix_of(self)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FieldLease {
    pub path: String,
    pub principal_id: String,
    pub principal_label: String,
    pub lease_token: u64,
    /// Monotonic millisecond deadline (`now_mono_ms + ttl_ms`).
    pub expires_at_mono_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseConflict {
    pub path: String,
    pub holder_principal_id: String,
    pub holder_label: String,
    pub holder_token: u64,
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum LeaseError {
    #[error("lease path must not be empty or root `/`")]
    EmptyPath,
    #[error("lease TTL must be greater than zero")]
    ZeroTtl,
    #[error("lease cap exceeded ({max} active leases per principal)")]
    CapExceeded { max: usize },
    #[error("lease held on `{}` by `{}`", .0.path, .0.holder_label)]
    Held(LeaseConflict),
    #[error("stale or mismatched lease token for `{path}` (expected {expected}, got {got})")]
    StaleToken {
        path: String,
        expected: u64,
        got: u64,
    },
    #[error("lease on `{path}` is not held by `{principal_id}`")]
    NotOwner { path: String, principal_id: String },
}

/// Pure, zero-I/O hierarchical lease table with monotonic fencing tokens and monotonic TTLs.
#[derive(Debug, Clone)]
pub struct LeaseTable {
    leases: BTreeMap<String, FieldLease>,
    next_token: u64,
    max_per_principal: usize,
}

impl Default for LeaseTable {
    fn default() -> Self {
        Self::new(64)
    }
}

impl LeaseTable {
    pub fn new(max_per_principal: usize) -> Self {
        Self {
            leases: BTreeMap::new(),
            next_token: 1,
            max_per_principal: max_per_principal.max(1),
        }
    }

    /// Acquires or refreshes a lease on `path` for `principal_id`.
    /// Same principal re-acquiring the exact path refreshes TTL and returns a fresh monotonic token.
    pub fn acquire(
        &mut self,
        path: &FieldPath,
        principal_id: &str,
        principal_label: &str,
        ttl_ms: u64,
        now_mono_ms: u64,
    ) -> Result<FieldLease, LeaseError> {
        if path.is_empty() {
            return Err(LeaseError::EmptyPath);
        }
        if ttl_ms == 0 {
            return Err(LeaseError::ZeroTtl);
        }
        self.evict_expired(now_mono_ms);

        // Check conflict with any other principal's active lease.
        for existing in self.leases.values() {
            let leased = FieldPath::parse(&existing.path);
            if leased.conflicts_with(path) && existing.principal_id != principal_id {
                return Err(LeaseError::Held(LeaseConflict {
                    path: existing.path.clone(),
                    holder_principal_id: existing.principal_id.clone(),
                    holder_label: existing.principal_label.clone(),
                    holder_token: existing.lease_token,
                }));
            }
        }

        let canonical = path.display();
        if !self.leases.contains_key(&canonical) {
            let owned = self
                .leases
                .values()
                .filter(|l| l.principal_id == principal_id)
                .count();
            if owned >= self.max_per_principal {
                return Err(LeaseError::CapExceeded {
                    max: self.max_per_principal,
                });
            }
        }

        let token = self.alloc_token();
        let lease = FieldLease {
            path: canonical.clone(),
            principal_id: principal_id.to_string(),
            principal_label: principal_label.to_string(),
            lease_token: token,
            expires_at_mono_ms: now_mono_ms.saturating_add(ttl_ms),
        };
        self.leases.insert(canonical, lease.clone());
        Ok(lease)
    }

    /// Renews an existing lease only if `principal_id` owns it AND `expected_token` matches.
    pub fn renew(
        &mut self,
        path: &FieldPath,
        principal_id: &str,
        expected_token: u64,
        ttl_ms: u64,
        now_mono_ms: u64,
    ) -> Result<FieldLease, LeaseError> {
        if path.is_empty() {
            return Err(LeaseError::EmptyPath);
        }
        if ttl_ms == 0 {
            return Err(LeaseError::ZeroTtl);
        }
        self.evict_expired(now_mono_ms);

        let canonical = path.display();
        let Some(existing) = self.leases.get_mut(&canonical) else {
            return Err(LeaseError::NotOwner {
                path: canonical,
                principal_id: principal_id.to_string(),
            });
        };
        if existing.principal_id != principal_id {
            return Err(LeaseError::Held(LeaseConflict {
                path: existing.path.clone(),
                holder_principal_id: existing.principal_id.clone(),
                holder_label: existing.principal_label.clone(),
                holder_token: existing.lease_token,
            }));
        }
        if existing.lease_token != expected_token {
            return Err(LeaseError::StaleToken {
                path: canonical,
                expected: existing.lease_token,
                got: expected_token,
            });
        }
        existing.expires_at_mono_ms = now_mono_ms.saturating_add(ttl_ms);
        Ok(existing.clone())
    }

    /// Verifies that `principal_id` may write to `target`.
    /// - Rejects if another principal holds any prefix-conflicting active lease.
    /// - If `presented_token` is `Some(tok)` and `principal_id` holds an exact lease on `target`,
    ///   verifies `tok == lease.lease_token` (fencing stale tabs/retries).
    pub fn check_write(
        &self,
        target: &FieldPath,
        principal_id: &str,
        presented_token: Option<u64>,
        now_mono_ms: u64,
    ) -> Result<(), LeaseError> {
        if target.is_empty() {
            return Err(LeaseError::EmptyPath);
        }
        for existing in self.leases.values() {
            if now_mono_ms >= existing.expires_at_mono_ms {
                continue;
            }
            let leased = FieldPath::parse(&existing.path);
            if !leased.conflicts_with(target) {
                continue;
            }
            if existing.principal_id != principal_id {
                return Err(LeaseError::Held(LeaseConflict {
                    path: existing.path.clone(),
                    holder_principal_id: existing.principal_id.clone(),
                    holder_label: existing.principal_label.clone(),
                    holder_token: existing.lease_token,
                }));
            }
            if let Some(tok) = presented_token {
                if tok != existing.lease_token {
                    return Err(LeaseError::StaleToken {
                        path: existing.path.clone(),
                        expected: existing.lease_token,
                        got: tok,
                    });
                }
            }
        }
        Ok(())
    }

    /// Releases a lease if owned by `principal_id`, or if `is_owner_override` is `true`
    /// (Host/Owner escape hatch for breaking stuck collaborator leases).
    pub fn release(
        &mut self,
        path: &FieldPath,
        principal_id: &str,
        is_owner_override: bool,
    ) -> Result<Option<FieldLease>, LeaseError> {
        if path.is_empty() {
            return Err(LeaseError::EmptyPath);
        }
        let canonical = path.display();
        if let Some(existing) = self.leases.get(&canonical) {
            if existing.principal_id != principal_id && !is_owner_override {
                return Err(LeaseError::NotOwner {
                    path: canonical,
                    principal_id: principal_id.to_string(),
                });
            }
        }
        Ok(self.leases.remove(&canonical))
    }

    /// Owner escape hatch: forcibly clears any conflicting leases and acquires `path` with a new token.
    pub fn steal(
        &mut self,
        path: &FieldPath,
        new_principal_id: &str,
        new_principal_label: &str,
        ttl_ms: u64,
        now_mono_ms: u64,
    ) -> Result<FieldLease, LeaseError> {
        if path.is_empty() {
            return Err(LeaseError::EmptyPath);
        }
        if ttl_ms == 0 {
            return Err(LeaseError::ZeroTtl);
        }
        self.leases.retain(|k, _| !FieldPath::parse(k).conflicts_with(path));
        self.acquire(path, new_principal_id, new_principal_label, ttl_ms, now_mono_ms)
    }

    /// Releases every active lease held by `principal_id` (e.g. on grant revocation or eviction).
    pub fn release_all_for_principal(&mut self, principal_id: &str) -> Vec<FieldLease> {
        let mut removed = Vec::new();
        self.leases.retain(|_, lease| {
            if lease.principal_id == principal_id {
                removed.push(lease.clone());
                false
            } else {
                true
            }
        });
        removed
    }

    /// Removes all leases whose monotonic deadline has passed, returning the evicted leases.
    pub fn evict_expired(&mut self, now_mono_ms: u64) -> Vec<FieldLease> {
        let mut evicted = Vec::new();
        self.leases.retain(|_, lease| {
            if now_mono_ms >= lease.expires_at_mono_ms {
                evicted.push(lease.clone());
                false
            } else {
                true
            }
        });
        evicted
    }

    pub fn get(&self, path: &FieldPath, now_mono_ms: u64) -> Option<&FieldLease> {
        let lease = self.leases.get(&path.display())?;
        (now_mono_ms < lease.expires_at_mono_ms).then_some(lease)
    }

    pub fn active(&self, now_mono_ms: u64) -> Vec<FieldLease> {
        self.leases
            .values()
            .filter(|l| now_mono_ms < l.expires_at_mono_ms)
            .cloned()
            .collect()
    }

    fn alloc_token(&mut self) -> u64 {
        let tok = self.next_token;
        self.next_token = self.next_token.saturating_add(1);
        tok
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_and_empty_paths_are_rejected_and_never_conflict() {
        assert_eq!(FieldPath::parse_non_empty(""), Err(LeaseError::EmptyPath));
        assert_eq!(FieldPath::parse_non_empty("/"), Err(LeaseError::EmptyPath));
        assert_eq!(FieldPath::parse_non_empty("///"), Err(LeaseError::EmptyPath));
        assert!(!FieldPath::parse("/").conflicts_with(&FieldPath::parse("node/n1/pos")));
    }

    #[test]
    fn principal_owned_token_fenced_and_monotonic_expiry() {
        let mut tbl = LeaseTable::default();
        let Ok(p) = FieldPath::parse_non_empty("surface/s1/control") else {
            panic!("valid path");
        };
        let Ok(l1) = tbl.acquire(&p, "grant-alex", "Alex", 10_000, 1_000) else {
            panic!("acquire");
        };
        assert_eq!(l1.lease_token, 1);

        // Same principal (e.g. second browser tab) does not conflict without a stale token.
        assert!(tbl.check_write(&p, "grant-alex", None, 2_000).is_ok());
        assert!(tbl.check_write(&p, "grant-alex", Some(1), 2_000).is_ok());
        // Stale fencing token is rejected even for the same principal!
        assert!(matches!(
            tbl.check_write(&p, "grant-alex", Some(99), 2_000),
            Err(LeaseError::StaleToken { expected: 1, got: 99, .. })
        ));

        // Another principal is blocked and cannot release it.
        assert!(matches!(
            tbl.check_write(&p, "grant-bob", None, 2_000),
            Err(LeaseError::Held(_))
        ));
        assert!(matches!(
            tbl.release(&p, "grant-bob", false),
            Err(LeaseError::NotOwner { .. })
        ));

        // Monotonic expiry clears it cleanly at now_mono_ms == 11_000.
        let evicted = tbl.evict_expired(11_000);
        assert_eq!(evicted.len(), 1);
        assert!(tbl.check_write(&p, "grant-bob", None, 11_000).is_ok());
    }

    #[test]
    fn owner_steal_bumps_token_and_invalidates_old_holder() {
        let mut tbl = LeaseTable::default();
        let Ok(p) = FieldPath::parse_non_empty("pc/Card.pc/padding") else {
            panic!("valid path");
        };
        let Ok(old) = tbl.acquire(&p, "grant-alex", "Alex", 30_000, 100) else {
            panic!("acquire");
        };
        let Ok(stolen) = tbl.steal(&p, "human", "Craig", 30_000, 200) else {
            panic!("steal");
        };
        assert!(stolen.lease_token > old.lease_token);
        assert!(matches!(
            tbl.renew(&p, "grant-alex", old.lease_token, 30_000, 300),
            Err(LeaseError::Held(_))
        ));
    }
}
