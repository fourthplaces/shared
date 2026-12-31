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
///
/// Inner segments are private and normalized/validated so no caller or deserialized payload can
/// smuggle slash-containing segments (`["doc/n1/title"]`) past prefix conflict detection.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct FieldPath(Vec<String>);

impl<'de> Deserialize<'de> for FieldPath {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = Vec::<String>::deserialize(deserializer)?;
        for seg in &raw {
            if seg.is_empty() || seg.contains('/') {
                return Err(serde::de::Error::custom(
                    "field path segments must be non-empty and must not contain '/'",
                ));
            }
        }
        Ok(Self(raw))
    }
}

impl FieldPath {
    /// Normalizes a list of segments (splitting any embedded `'/'` and discarding empty segments)
    /// so every `FieldPath` uses one canonical segment representation.
    pub fn new(segments: Vec<String>) -> Self {
        Self(
            segments
                .into_iter()
                .flat_map(|s| s.split('/').map(str::to_string).collect::<Vec<_>>())
                .filter(|s| !s.is_empty())
                .collect(),
        )
    }

    /// Strict constructor that rejects empty paths, empty segments, or segments containing `'/'`.
    pub fn from_segments(segments: Vec<String>) -> Result<Self, LeaseError> {
        if segments.is_empty() {
            return Err(LeaseError::EmptyPath);
        }
        for seg in &segments {
            if seg.is_empty() || seg.contains('/') {
                return Err(LeaseError::InvalidSegment(seg.clone()));
            }
        }
        Ok(Self(segments))
    }

    pub fn segments(&self) -> &[String] {
        &self.0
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
    #[error("invalid lease path segment `{0}` (must be non-empty and contain no `/`)")]
    InvalidSegment(String),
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
    #[error("lease fencing token space exhausted (u64::MAX reached)")]
    TokenExhausted,
}

const DEFAULT_MAX_RETAINED_PATH_HISTORY: usize = 4096;

/// Pure, zero-I/O hierarchical lease table with monotonic fencing tokens and monotonic TTLs.
#[derive(Debug, Clone)]
pub struct LeaseTable {
    leases: BTreeMap<String, FieldLease>,
    /// Bounded monotonic high-water fencing token per canonical path. When inactive path entries
    /// exceed `max_retained_path_history`, the lowest-token inactive entries are compacted into
    /// `min_token_floor` so memory stays bounded while monotonic fencing is strictly preserved.
    highest_token_by_path: BTreeMap<String, u64>,
    /// Minimum valid token floor (initialized above pre-restart high-water token via
    /// [`Self::with_initial_token`] and raised whenever inactive path history is compacted).
    min_token_floor: u64,
    next_token: u64,
    max_per_principal: usize,
    max_retained_path_history: usize,
}

impl Default for LeaseTable {
    fn default() -> Self {
        Self::new(64)
    }
}

impl LeaseTable {
    pub fn new(max_per_principal: usize) -> Self {
        Self::with_initial_token(max_per_principal, 1)
    }

    /// Creates a lease table whose allocated tokens start at `initial_token.max(1)`, rejecting any
    /// presented token strictly below `initial_token.max(1)` (restart-safe fencing floor).
    pub fn with_initial_token(max_per_principal: usize, initial_token: u64) -> Self {
        let start = initial_token.max(1);
        Self {
            leases: BTreeMap::new(),
            highest_token_by_path: BTreeMap::new(),
            min_token_floor: start,
            next_token: start,
            max_per_principal: max_per_principal.max(1),
            max_retained_path_history: DEFAULT_MAX_RETAINED_PATH_HISTORY,
        }
    }

    /// Configures the maximum number of per-path high-water fencing tokens retained before
    /// compacting oldest inactive paths into `min_token_floor`.
    pub fn with_max_retained_path_history(mut self, cap: usize) -> Self {
        self.max_retained_path_history = cap.max(1);
        self
    }

    /// Returns the next token that will be allocated (hosts can persist this across restarts and
    /// pass it into [`Self::with_initial_token`]).
    pub fn next_token(&self) -> u64 {
        self.next_token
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

        let token = self.alloc_token()?;
        let lease = FieldLease {
            path: canonical.clone(),
            principal_id: principal_id.to_string(),
            principal_label: principal_label.to_string(),
            lease_token: token,
            expires_at_mono_ms: now_mono_ms.saturating_add(ttl_ms),
        };
        self.highest_token_by_path.insert(canonical.clone(), token);
        self.leases.insert(canonical, lease.clone());
        self.compact_path_history_if_needed();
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
    /// - If `presented_token` is `Some(tok)`, verifies BOTH exact match against any active
    ///   conflicting lease AND monotonicity against `highest_token_by_path` (so an expired token
    ///   is STILL rejected even after a newer lease has been acquired and released).
    /// - For strict lease-mandatory fencing where callers cannot omit a token, use
    ///   [`Self::check_write_fenced`].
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
        let mut matched_active_token = false;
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
                if leased.is_prefix_of(target) {
                    matched_active_token = true;
                }
            }
        }
        if let Some(tok) = presented_token {
            // `min_token_floor` summarizes evicted *inactive* path history. A currently active
            // lease covering `target` (`matched_active_token`) has continuously fenced every
            // conflicting path since its token was allocated, so it remains valid even when newer
            // unrelated inactive paths compact into `min_token_floor`.
            if !matched_active_token && tok < self.min_token_floor {
                return Err(LeaseError::StaleToken {
                    path: target.display(),
                    expected: self.min_token_floor,
                    got: tok,
                });
            }
            for (path_str, &high_tok) in &self.highest_token_by_path {
                if FieldPath::parse(path_str).conflicts_with(target) && tok < high_tok {
                    return Err(LeaseError::StaleToken {
                        path: path_str.clone(),
                        expected: high_tok,
                        got: tok,
                    });
                }
            }
        }
        Ok(())
    }

    /// Strict lease-fenced write check: requires `principal_id` to hold a currently active lease
    /// covering `target` (same path or ancestor) whose exact `lease_token == presented_token`, AND
    /// rejects any token below the highest token ever issued on any conflicting path.
    pub fn check_write_fenced(
        &self,
        target: &FieldPath,
        principal_id: &str,
        presented_token: u64,
        now_mono_ms: u64,
    ) -> Result<(), LeaseError> {
        self.check_write(target, principal_id, Some(presented_token), now_mono_ms)?;
        let mut covered = false;
        for existing in self.leases.values() {
            if now_mono_ms >= existing.expires_at_mono_ms {
                continue;
            }
            let leased = FieldPath::parse(&existing.path);
            if leased.is_prefix_of(target)
                && existing.principal_id == principal_id
                && existing.lease_token == presented_token
            {
                covered = true;
                break;
            }
        }
        if !covered {
            return Err(LeaseError::NotOwner {
                path: target.display(),
                principal_id: principal_id.to_string(),
            });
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

    fn alloc_token(&mut self) -> Result<u64, LeaseError> {
        let tok = self.next_token;
        self.next_token = self
            .next_token
            .checked_add(1)
            .ok_or(LeaseError::TokenExhausted)?;
        Ok(tok)
    }

    /// Bounds `highest_token_by_path` to `max_retained_path_history` by compacting the lowest-token
    /// inactive entries into `min_token_floor`, strictly preserving monotonic fencing while
    /// keeping memory bounded under long-lived dynamic path churn.
    fn compact_path_history_if_needed(&mut self) {
        if self.highest_token_by_path.len() <= self.max_retained_path_history {
            return;
        }
        let excess = self
            .highest_token_by_path
            .len()
            .saturating_sub(self.max_retained_path_history);
        let mut inactive: Vec<(u64, String)> = self
            .highest_token_by_path
            .iter()
            .filter(|(k, _)| !self.leases.contains_key(*k))
            .map(|(k, &tok)| (tok, k.clone()))
            .collect();
        inactive.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        for (tok, key) in inactive.into_iter().take(excess) {
            self.highest_token_by_path.remove(&key);
            self.min_token_floor = self.min_token_floor.max(tok.saturating_add(1));
        }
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

    #[test]
    fn field_path_rejects_embedded_slashes_on_deserialize_and_fences_released_tokens() {
        let bad: Result<FieldPath, _> = serde_json::from_str(r#"["doc/n1/title"]"#);
        assert!(bad.is_err(), "slash-smuggled segment must be rejected");
        let empty_seg: Result<FieldPath, _> = serde_json::from_str(r#"["doc","","title"]"#);
        assert!(empty_seg.is_err());

        let normalized = FieldPath::new(vec!["doc/n1/title".to_string()]);
        assert_eq!(normalized.segments(), &["doc", "n1", "title"]);
        let Ok(parent) = FieldPath::parse_non_empty("doc/n1") else {
            panic!("parse parent");
        };
        assert!(parent.conflicts_with(&normalized));

        // Expired token 1 must STILL fail after Bob acquires and releases token 2.
        let mut tbl = LeaseTable::default();
        let Ok(l1) = tbl.acquire(&parent, "alice", "Alice", 1_000, 100) else {
            panic!("acquire l1");
        };
        let Ok(l2) = tbl.acquire(&parent, "bob", "Bob", 1_000, 2_000) else {
            panic!("acquire l2");
        };
        assert!(l2.lease_token > l1.lease_token);
        assert!(tbl.release(&parent, "bob", false).is_ok());

        assert!(matches!(
            tbl.check_write(&normalized, "alice", Some(l1.lease_token), 2_100),
            Err(LeaseError::StaleToken {
                expected,
                got,
                ..
            }) if expected == l2.lease_token && got == l1.lease_token
        ));
        assert!(matches!(
            tbl.check_write_fenced(&normalized, "alice", l1.lease_token, 2_100),
            Err(LeaseError::StaleToken { .. })
        ));
        assert!(matches!(
            tbl.check_write_fenced(&normalized, "bob", l2.lease_token, 2_100),
            Err(LeaseError::NotOwner { .. })
        ));

        // Restarting with persisted `next_token` rejects stale pre-restart tokens even with no active lease.
        let restarted = LeaseTable::with_initial_token(64, tbl.next_token());
        assert!(matches!(
            restarted.check_write(&normalized, "alice", Some(l2.lease_token), 3_000),
            Err(LeaseError::StaleToken { .. })
        ));
    }

    #[test]
    fn token_exhaustion_fails_closed_and_path_history_compacts_monotonically() {
        let mut exhausted = LeaseTable::with_initial_token(8, u64::MAX);
        let Ok(p) = FieldPath::parse_non_empty("doc/a") else {
            panic!("valid path");
        };
        assert_eq!(
            exhausted.acquire(&p, "u1", "U1", 1000, 1),
            Err(LeaseError::TokenExhausted)
        );

        let mut bounded = LeaseTable::new(8).with_max_retained_path_history(2);
        let Ok(p1) = FieldPath::parse_non_empty("doc/1") else {
            panic!("valid path");
        };
        let Ok(p2) = FieldPath::parse_non_empty("doc/2") else {
            panic!("valid path");
        };
        let Ok(p3) = FieldPath::parse_non_empty("doc/3") else {
            panic!("valid path");
        };
        let Ok(l1) = bounded.acquire(&p1, "u1", "U1", 10, 100) else {
            panic!("acquire 1");
        };
        assert!(bounded.release(&p1, "u1", false).is_ok());
        let Ok(_l2) = bounded.acquire(&p2, "u1", "U1", 10, 101) else {
            panic!("acquire 2");
        };
        assert!(bounded.release(&p2, "u1", false).is_ok());
        let Ok(l3) = bounded.acquire(&p3, "u1", "U1", 10, 102) else {
            panic!("acquire 3");
        };
        assert!(bounded.highest_token_by_path.len() <= 2);
        assert!(matches!(
            bounded.check_write(&p1, "u1", Some(l1.lease_token), 105),
            Err(LeaseError::StaleToken { .. })
        ));
        assert!(bounded
            .check_write_fenced(&p3, "u1", l3.lease_token, 105)
            .is_ok());

        // Continuously renewing an old active lease MUST NOT pin `highest_token_by_path` and cause
        // unbounded memory growth under churn on unrelated paths, while the renewed active lease
        // stays valid and evicted/cross-path stale tokens remain fenced!
        let mut churn = LeaseTable::new(8).with_max_retained_path_history(4);
        let Ok(pinned_path) = FieldPath::parse_non_empty("pinned/root") else {
            panic!("valid path");
        };
        let Ok(pinned_child) = FieldPath::parse_non_empty("pinned/root/leaf") else {
            panic!("valid path");
        };
        let Ok(pinned_lease) = churn.acquire(&pinned_path, "alice", "Alice", 50, 1_000) else {
            panic!("acquire pinned");
        };
        let mut first_churn_tok = 0;
        let mut first_churn_path = None;
        for i in 0..64_u64 {
            let now = 1_010 + i * 10;
            assert!(churn
                .renew(&pinned_path, "alice", pinned_lease.lease_token, 50, now)
                .is_ok());
            let Ok(ephemeral) = FieldPath::parse_non_empty(&format!("ephemeral/{i}")) else {
                panic!("valid path");
            };
            let Ok(l) = churn.acquire(&ephemeral, "bob", "Bob", 5, now) else {
                panic!("acquire ephemeral");
            };
            if i == 0 {
                first_churn_tok = l.lease_token;
                first_churn_path = Some(ephemeral.clone());
            }
            assert!(churn.release(&ephemeral, "bob", false).is_ok());
        }
        assert!(
            churn.highest_token_by_path.len() <= 5,
            "path history must stay bounded despite long-lived renewed active lease, got {}",
            churn.highest_token_by_path.len()
        );
        // Active renewed lease still passes both check_write and check_write_fenced on self & child!
        let check_now = 1_650;
        assert!(churn
            .check_write(&pinned_path, "alice", Some(pinned_lease.lease_token), check_now)
            .is_ok());
        assert!(churn
            .check_write_fenced(&pinned_child, "alice", pinned_lease.lease_token, check_now)
            .is_ok());
        // Stale evicted token AND cross-path reuse of the pinned token are rejected!
        let Some(first_path) = first_churn_path else {
            panic!("recorded first churn path");
        };
        assert!(matches!(
            churn.check_write(&first_path, "bob", Some(first_churn_tok), check_now),
            Err(LeaseError::StaleToken { .. })
        ));
        assert!(matches!(
            churn.check_write(&first_path, "alice", Some(pinned_lease.lease_token), check_now),
            Err(LeaseError::StaleToken { .. })
        ));
    }
}
