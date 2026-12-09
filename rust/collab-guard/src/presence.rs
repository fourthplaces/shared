//! Domain-free, monotonic-clock multiplayer presence switchboard (`PresenceSwitchboard<P>`).
//!
//! Shared across local-first hubs and studios (Mothership board presence, Dotwork canvas presence,
//! and future Fourthplaces surfaces) while keeping each app's payload `P` and causal document clock
//! 100% sovereign.
//!
//! Design properties:
//! - Pure, synchronous, zero-`tokio`: callers pass monotonic `now_ms: u64` (immune to wall-clock jumps).
//! - Multi-device safe: keyed by `session_id` while grouping by `principal_id` so one person on a
//!   MacBook + companion iPad shares one deterministic `palette_slot`, never fights themselves,
//!   and routes "show me this" to `most_recent_session_for(principal_id)`.
//! - Smooth laptop-sleep grace: sessions transition `Active` → `Away` after `away_after_ms` and
//!   expire after `suspend_grace_ms` (default 15s), avoiding violent cursor flicker.
//! - Instant cascade teardown: `revoke_principal(principal_id)` removes every session for that
//!   grant immediately.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Errors returned when a caller attempts to mutate a presence session it does not own.
#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PresenceError {
    #[error("presence session `{session_id}` belongs to another principal")]
    SessionOwnedByAnotherPrincipal { session_id: String },
}

/// Default idle threshold before a live session dims to `Away` (8 seconds).
pub const DEFAULT_AWAY_AFTER_MS: u64 = 8_000;

/// Default grace period after `Away` (or soft disconnect) before expiring (15 seconds).
pub const DEFAULT_SUSPEND_GRACE_MS: u64 = 15_000;

/// Default size of the non-colliding participant color palette.
pub const DEFAULT_PALETTE_SIZE: u8 = 8;

/// Canonical calm muted editorial participant palette shared across Rust, TypeScript
/// (`@fourthplaces/surface-port`), and Swift (`SurfacePort.swift`) so every person's badge and
/// cursor color matches identically across Mothership, Dotwork, and future Fourthplaces apps.
pub const DEFAULT_PARTICIPANT_PALETTE: [&str; 8] = [
    "#5B84A6", // muted slate blue
    "#C67D3B", // warm ochre
    "#3F8B6D", // calm sage
    "#7E6B9B", // muted plum
    "#B8863B", // soft amber
    "#4B8D8B", // muted teal
    "#B46552", // soft terracotta
    "#5E6E9E", // dusty indigo
];

/// Returns the deterministic hex color for `slot` wrapping cleanly over [`DEFAULT_PARTICIPANT_PALETTE`].
pub fn palette_color_for_slot(slot: u8) -> &'static str {
    DEFAULT_PARTICIPANT_PALETTE[usize::from(slot) % DEFAULT_PARTICIPANT_PALETTE.len()]
}

/// Default cap on concurrent sessions per principal (prevents runaway reconnect leaks).
pub const DEFAULT_MAX_SESSIONS_PER_PRINCIPAL: usize = 8;

/// Default TTL for non-destructive surface laser pings (3 seconds).
pub const DEFAULT_SURFACE_PING_TTL_MS: u64 = 3_000;

/// Maximum allowed TTL for a surface laser ping (8 seconds).
pub const MAX_SURFACE_PING_TTL_MS: u64 = 8_000;

/// Hard cap on simultaneously stored active pings (evicts oldest on overflow).
const MAX_ACTIVE_PINGS: usize = 64;

/// Non-destructive normalized `(0..1, 0..1)` laser-point ripple dropped by any viewer on any
/// surface (including unmodified `single_driver` Remote Desktop / WebRTC streams).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SurfacePing {
    pub ping_id: u64,
    pub surface_id: String,
    pub session_id: String,
    pub principal_id: String,
    pub label: String,
    pub palette_slot: u8,
    pub norm_x: f32,
    pub norm_y: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    pub at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PresenceConfig {
    pub away_after_ms: u64,
    pub suspend_grace_ms: u64,
    pub palette_size: u8,
    pub max_sessions_per_principal: usize,
}

impl Default for PresenceConfig {
    fn default() -> Self {
        Self {
            away_after_ms: DEFAULT_AWAY_AFTER_MS,
            suspend_grace_ms: DEFAULT_SUSPEND_GRACE_MS,
            palette_size: DEFAULT_PALETTE_SIZE,
            max_sessions_per_principal: DEFAULT_MAX_SESSIONS_PER_PRINCIPAL,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceStatus {
    Active,
    Away,
}

/// One live device/tab presence entry belonging to an authenticated principal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PresenceEntry<P> {
    pub session_id: String,
    pub principal_id: String,
    pub label: String,
    pub palette_slot: u8,
    pub status: PresenceStatus,
    pub updated_at_ms: u64,
    pub last_active_at_ms: u64,
    pub payload: P,
}

/// Changes detected during [`PresenceSwitchboard::sweep`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PresenceSweepDiff<P> {
    pub transitioned_to_away: Vec<String>,
    pub expired: Vec<PresenceEntry<P>>,
}

impl<P> PresenceSweepDiff<P> {
    pub fn is_empty(&self) -> bool {
        self.transitioned_to_away.is_empty() && self.expired.is_empty()
    }
}

#[derive(Debug, Clone)]
struct StoredPresence<P> {
    entry: PresenceEntry<P>,
    away_since_ms: Option<u64>,
}

/// Generic, deterministic presence switchboard parameterized by app-local payload `P`.
#[derive(Debug, Clone)]
pub struct PresenceSwitchboard<P> {
    config: PresenceConfig,
    sessions: HashMap<String, StoredPresence<P>>,
    principal_slots: HashMap<String, u8>,
    pings: Vec<SurfacePing>,
    next_ping_id: u64,
}

impl<P> Default for PresenceSwitchboard<P> {
    fn default() -> Self {
        Self::new(PresenceConfig::default())
    }
}

impl<P> PresenceSwitchboard<P> {
    pub fn new(config: PresenceConfig) -> Self {
        let safe_config = PresenceConfig {
            palette_size: config.palette_size.max(1),
            max_sessions_per_principal: config.max_sessions_per_principal.max(1),
            ..config
        };
        Self {
            config: safe_config,
            sessions: HashMap::new(),
            principal_slots: HashMap::new(),
            pings: Vec::new(),
            next_ping_id: 1,
        }
    }

    pub fn config(&self) -> PresenceConfig {
        self.config
    }

    pub fn len(&self) -> usize {
        self.sessions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.sessions.is_empty()
    }

    /// Returns the assigned palette slot for `principal_id`, if already assigned.
    pub fn palette_slot_for(&self, principal_id: &str) -> Option<u8> {
        self.principal_slots.get(principal_id).copied()
    }

    /// Deterministically assigns a non-colliding palette slot for `principal_id` (reusing any
    /// existing slot for the same principal, then preferring unused slots starting from a stable hash).
    pub fn assign_palette_slot(&mut self, principal_id: &str) -> u8 {
        if let Some(&existing) = self.principal_slots.get(principal_id) {
            return existing;
        }
        let palette_len = self.config.palette_size.max(1);
        let start = stable_slot_seed(principal_id, palette_len);
        let mut counts = vec![0usize; usize::from(palette_len)];
        for &slot in self.principal_slots.values() {
            if let Some(c) = counts.get_mut(usize::from(slot)) {
                *c += 1;
            }
        }
        let mut best_slot = start;
        let mut best_count = usize::MAX;
        for offset in 0..palette_len {
            let candidate = (start + offset) % palette_len;
            let count = counts.get(usize::from(candidate)).copied().unwrap_or(0);
            if count < best_count {
                best_count = count;
                best_slot = candidate;
                if count == 0 {
                    break;
                }
            }
        }
        self.principal_slots
            .insert(principal_id.to_string(), best_slot);
        best_slot
    }

    /// Inserts or updates a live session owned by `principal_id`, marking it `Active` and enforcing
    /// both session ownership (one principal can never hijack another's `session_id`) and the
    /// per-principal session cap.
    pub fn upsert(
        &mut self,
        session_id: impl Into<String>,
        principal_id: impl Into<String>,
        label: impl Into<String>,
        payload: P,
        now_ms: u64,
    ) -> Result<PresenceEntry<P>, PresenceError>
    where
        P: Clone,
    {
        let session_id = session_id.into();
        let principal_id = principal_id.into();
        let label = label.into();

        if let Some(existing) = self.sessions.get(&session_id) {
            if existing.entry.principal_id != principal_id {
                return Err(PresenceError::SessionOwnedByAnotherPrincipal { session_id });
            }
        }

        let palette_slot = self.assign_palette_slot(&principal_id);

        if !self.sessions.contains_key(&session_id) {
            let mut same_principal: Vec<(u64, String)> = self
                .sessions
                .values()
                .filter(|s| s.entry.principal_id == principal_id)
                .map(|s| (s.entry.updated_at_ms, s.entry.session_id.clone()))
                .collect();
            if same_principal.len() >= self.config.max_sessions_per_principal {
                same_principal.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                let excess = same_principal
                    .len()
                    .saturating_sub(self.config.max_sessions_per_principal - 1);
                for (_, old_sid) in same_principal.into_iter().take(excess) {
                    self.sessions.remove(&old_sid);
                }
            }
        }

        let entry = PresenceEntry {
            session_id: session_id.clone(),
            principal_id,
            label,
            palette_slot,
            status: PresenceStatus::Active,
            updated_at_ms: now_ms,
            last_active_at_ms: now_ms,
            payload,
        };
        self.sessions.insert(
            session_id,
            StoredPresence {
                entry: entry.clone(),
                away_since_ms: None,
            },
        );
        Ok(entry)
    }

    /// Transitions a session into `Away` strictly if owned by `owner_principal_id`.
    pub fn mark_away(
        &mut self,
        session_id: &str,
        owner_principal_id: &str,
        now_ms: u64,
    ) -> Result<bool, PresenceError> {
        let Some(stored) = self.sessions.get_mut(session_id) else {
            return Ok(false);
        };
        if stored.entry.principal_id != owner_principal_id {
            return Err(PresenceError::SessionOwnedByAnotherPrincipal {
                session_id: session_id.to_string(),
            });
        }
        let changed = stored.entry.status != PresenceStatus::Away;
        stored.entry.status = PresenceStatus::Away;
        stored.entry.updated_at_ms = now_ms;
        if stored.away_since_ms.is_none() {
            stored.away_since_ms = Some(now_ms);
        }
        Ok(changed)
    }

    /// Immediately removes one session strictly if owned by `owner_principal_id`, releasing the
    /// principal's palette slot if no other sessions remain for that principal.
    pub fn remove_session(
        &mut self,
        session_id: &str,
        owner_principal_id: &str,
    ) -> Result<Option<PresenceEntry<P>>, PresenceError> {
        if let Some(stored) = self.sessions.get(session_id) {
            if stored.entry.principal_id != owner_principal_id {
                return Err(PresenceError::SessionOwnedByAnotherPrincipal {
                    session_id: session_id.to_string(),
                });
            }
        } else {
            return Ok(None);
        }
        let Some(removed) = self.sessions.remove(session_id).map(|s| s.entry) else {
            return Ok(None);
        };
        self.gc_unused_slot(&removed.principal_id);
        Ok(Some(removed))
    }

    /// Instantly removes ALL sessions and active pings belonging to `principal_id` (used on Hub grant revocation).
    pub fn revoke_principal(&mut self, principal_id: &str) -> Vec<PresenceEntry<P>> {
        let to_remove: Vec<String> = self
            .sessions
            .values()
            .filter(|s| s.entry.principal_id == principal_id)
            .map(|s| s.entry.session_id.clone())
            .collect();
        let mut removed = Vec::with_capacity(to_remove.len());
        for sid in to_remove {
            if let Some(s) = self.sessions.remove(&sid) {
                removed.push(s.entry);
            }
        }
        self.pings.retain(|p| p.principal_id != principal_id);
        self.principal_slots.remove(principal_id);
        removed
    }

    /// Drops a non-destructive laser ping on `surface_id` at normalized `(norm_x, norm_y)` (`0..=1`).
    #[allow(clippy::too_many_arguments)]
    pub fn emit_ping(
        &mut self,
        surface_id: impl Into<String>,
        session_id: impl Into<String>,
        principal_id: impl Into<String>,
        label: impl Into<String>,
        norm_x: f32,
        norm_y: f32,
        caption: Option<String>,
        ttl_ms: Option<u64>,
        now_ms: u64,
    ) -> SurfacePing {
        self.pings.retain(|p| p.expires_at_ms > now_ms);
        let principal_id = principal_id.into();
        let palette_slot = self.assign_palette_slot(&principal_id);
        let ttl = ttl_ms
            .unwrap_or(DEFAULT_SURFACE_PING_TTL_MS)
            .clamp(500, MAX_SURFACE_PING_TTL_MS);
        let ping = SurfacePing {
            ping_id: self.next_ping_id,
            surface_id: surface_id.into(),
            session_id: session_id.into(),
            principal_id,
            label: label.into(),
            palette_slot,
            norm_x: if norm_x.is_finite() { norm_x.clamp(0.0, 1.0) } else { 0.5 },
            norm_y: if norm_y.is_finite() { norm_y.clamp(0.0, 1.0) } else { 0.5 },
            caption: caption
                .map(|c| c.trim().chars().take(120).collect::<String>())
                .filter(|c| !c.is_empty()),
            at_ms: now_ms,
            expires_at_ms: now_ms.saturating_add(ttl),
        };
        self.next_ping_id = self.next_ping_id.saturating_add(1);
        if self.pings.len() >= MAX_ACTIVE_PINGS {
            let excess = self.pings.len().saturating_sub(MAX_ACTIVE_PINGS - 1);
            self.pings.drain(0..excess);
        }
        self.pings.push(ping.clone());
        ping
    }

    /// Active unexpired laser pings targeting `surface_id` at `now_ms`.
    pub fn active_pings_for(&self, surface_id: &str, now_ms: u64) -> Vec<SurfacePing> {
        self.pings
            .iter()
            .filter(|p| p.surface_id == surface_id && p.expires_at_ms > now_ms)
            .cloned()
            .collect()
    }

    /// All active unexpired laser pings across all surfaces at `now_ms`.
    pub fn all_active_pings(&self, now_ms: u64) -> Vec<SurfacePing> {
        self.pings
            .iter()
            .filter(|p| p.expires_at_ms > now_ms)
            .cloned()
            .collect()
    }

    /// Advances idle/grace timers against monotonic `now_ms`:
    /// - Active sessions quiet for `>= away_after_ms` dim to `Away`.
    /// - `Away` sessions past `suspend_grace_ms` expire and are removed.
    pub fn sweep(&mut self, now_ms: u64) -> PresenceSweepDiff<P> {
        let mut transitioned_to_away = Vec::new();
        let mut expired_ids = Vec::new();

        for stored in self.sessions.values_mut() {
            match stored.entry.status {
                PresenceStatus::Active => {
                    let idle_ms = now_ms.saturating_sub(stored.entry.last_active_at_ms);
                    if idle_ms >= self.config.away_after_ms {
                        stored.entry.status = PresenceStatus::Away;
                        let away_at = stored
                            .entry
                            .last_active_at_ms
                            .saturating_add(self.config.away_after_ms);
                        stored.away_since_ms = Some(away_at);
                        if now_ms.saturating_sub(away_at) >= self.config.suspend_grace_ms {
                            expired_ids.push(stored.entry.session_id.clone());
                        } else {
                            transitioned_to_away.push(stored.entry.session_id.clone());
                        }
                    }
                }
                PresenceStatus::Away => {
                    let away_at = stored.away_since_ms.unwrap_or(stored.entry.updated_at_ms);
                    if now_ms.saturating_sub(away_at) >= self.config.suspend_grace_ms {
                        expired_ids.push(stored.entry.session_id.clone());
                    }
                }
            }
        }

        let mut expired = Vec::with_capacity(expired_ids.len());
        for sid in expired_ids {
            if let Some(s) = self.sessions.remove(&sid) {
                self.gc_unused_slot(&s.entry.principal_id);
                expired.push(s.entry);
            }
        }
        self.pings.retain(|p| p.expires_at_ms > now_ms);
        transitioned_to_away.sort();
        expired.sort_by(|a, b| {
            a.principal_id
                .cmp(&b.principal_id)
                .then_with(|| a.session_id.cmp(&b.session_id))
        });
        PresenceSweepDiff {
            transitioned_to_away,
            expired,
        }
    }

    /// Returns the single most recently active session for `principal_id` (useful for steering
    /// "show me this" to the exact device a person is currently touching).
    pub fn most_recent_session_for(&self, principal_id: &str) -> Option<&PresenceEntry<P>> {
        self.sessions
            .values()
            .filter(|s| s.entry.principal_id == principal_id)
            .max_by(|a, b| {
                a.entry
                    .last_active_at_ms
                    .cmp(&b.entry.last_active_at_ms)
                    .then_with(|| a.entry.session_id.cmp(&b.entry.session_id))
            })
            .map(|s| &s.entry)
    }

    /// Principal-deduplicated roster (one canonical entry per `principal_id`, preferring `Active`
    /// over `Away` and then highest `last_active_at_ms`), so a solo human on Mac + iPad renders as
    /// ONE avatar chip while per-session routing remains intact underneath.
    pub fn deduped_principals(&self) -> Vec<PresenceEntry<P>>
    where
        P: Clone,
    {
        let mut by_principal: BTreeMap<&str, &PresenceEntry<P>> = BTreeMap::new();
        for stored in self.sessions.values() {
            let cand = &stored.entry;
            match by_principal.get(cand.principal_id.as_str()) {
                None => {
                    by_principal.insert(cand.principal_id.as_str(), cand);
                }
                Some(&cur) => {
                    let cand_rank = (
                        cand.status == PresenceStatus::Active,
                        cand.last_active_at_ms,
                        cand.session_id.as_str(),
                    );
                    let cur_rank = (
                        cur.status == PresenceStatus::Active,
                        cur.last_active_at_ms,
                        cur.session_id.as_str(),
                    );
                    if cand_rank > cur_rank {
                        by_principal.insert(cand.principal_id.as_str(), cand);
                    }
                }
            }
        }
        by_principal.into_values().cloned().collect()
    }

    /// Deterministic snapshot of all live sessions ordered by `(principal_id, session_id)`.
    pub fn snapshot(&self) -> Vec<PresenceEntry<P>>
    where
        P: Clone,
    {
        let mut ordered: BTreeMap<(&str, &str), PresenceEntry<P>> = BTreeMap::new();
        for stored in self.sessions.values() {
            ordered.insert(
                (&stored.entry.principal_id, &stored.entry.session_id),
                stored.entry.clone(),
            );
        }
        ordered.into_values().collect()
    }

    fn gc_unused_slot(&mut self, principal_id: &str) {
        let still_present = self
            .sessions
            .values()
            .any(|s| s.entry.principal_id == principal_id);
        if !still_present {
            self.principal_slots.remove(principal_id);
        }
    }
}

fn stable_slot_seed(principal_id: &str, palette_size: u8) -> u8 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in principal_id.as_bytes() {
        hash ^= u64::from(*b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    let m = u64::from(palette_size.max(1));
    u8::try_from(hash % m).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn non_colliding_slots_multi_device_grouping_and_grace_expiry() {
        let mut sb: PresenceSwitchboard<&'static str> = PresenceSwitchboard::new(PresenceConfig {
            away_after_ms: 8_000,
            suspend_grace_ms: 15_000,
            palette_size: 4,
            max_sessions_per_principal: 2,
        });

        let Ok(craig_mac) = sb.upsert("s1", "local", "Craig", "board", 1_000) else {
            panic!("upsert s1");
        };
        let Ok(craig_ipad) = sb.upsert("s2", "local", "Craig", "surface:dotwork", 2_000) else {
            panic!("upsert s2");
        };
        let Ok(alex) = sb.upsert("s3", "grant:g_alex", "Alex", "board", 2_500) else {
            panic!("upsert s3");
        };

        // Cross-principal session hijack attempts (upsert, mark_away, remove) MUST fail closed!
        assert!(matches!(
            sb.upsert("s1", "grant:g_alex", "Alex", "hijack", 2_600),
            Err(PresenceError::SessionOwnedByAnotherPrincipal { .. })
        ));
        assert!(matches!(
            sb.mark_away("s1", "grant:g_alex", 2_600),
            Err(PresenceError::SessionOwnedByAnotherPrincipal { .. })
        ));
        assert!(matches!(
            sb.remove_session("s1", "grant:g_alex"),
            Err(PresenceError::SessionOwnedByAnotherPrincipal { .. })
        ));

        // Same principal shares one palette slot across devices; distinct principal gets a distinct slot.
        assert_eq!(craig_mac.palette_slot, craig_ipad.palette_slot);
        assert_ne!(craig_mac.palette_slot, alex.palette_slot);

        // Most recent session points to Craig's iPad (2_000 > 1_000).
        assert_eq!(
            sb.most_recent_session_for("local").map(|e| e.session_id.as_str()),
            Some("s2")
        );

        // Soft disconnect by owner enters Away without expiring during the 15s grace window.
        assert_eq!(sb.mark_away("s3", "grant:g_alex", 3_000), Ok(true));
        let mid_sweep = sb.sweep(12_000);
        assert!(mid_sweep.expired.is_empty());
        assert_eq!(sb.len(), 3);

        // Past 15s grace window from 3_000 (at 18_000), Alex's session expires cleanly.
        let end_sweep = sb.sweep(18_000);
        assert_eq!(end_sweep.expired.len(), 1);
        assert_eq!(
            end_sweep.expired.first().map(|e| e.principal_id.as_str()),
            Some("grant:g_alex")
        );
        assert_eq!(sb.palette_slot_for("grant:g_alex"), None);

        // Revoking a principal wipes all of its sessions immediately.
        let revoked = sb.revoke_principal("local");
        assert_eq!(revoked.len(), 2);
        assert!(sb.is_empty());
    }

    #[test]
    fn deduped_principals_and_surface_pings_expire_and_revoke() {
        let mut sb: PresenceSwitchboard<&'static str> = PresenceSwitchboard::default();
        let _ = sb.upsert("mac", "local", "Craig", "board", 1_000);
        let _ = sb.upsert("ipad", "local", "Craig", "surface:s1", 2_000);
        let _ = sb.upsert("alex-1", "grant:g_alex", "Alex", "surface:s1", 1_500);

        // Two devices for Craig collapse to ONE principal entry (preferring latest active `ipad`).
        let deduped = sb.deduped_principals();
        assert_eq!(deduped.len(), 2);
        let craig = deduped.iter().find(|e| e.principal_id == "local").unwrap();
        assert_eq!(craig.session_id, "ipad");

        // Emit laser pings (coordinates clamped to 0..=1).
        let p = sb.emit_ping(
            "surf_rd",
            "alex-1",
            "grant:g_alex",
            "Alex",
            1.4,
            -0.2,
            Some("Check this button".into()),
            Some(3_000),
            2_000,
        );
        assert_eq!(p.norm_x, 1.0);
        assert_eq!(p.norm_y, 0.0);
        assert_eq!(sb.active_pings_for("surf_rd", 4_999).len(), 1);
        assert_eq!(sb.active_pings_for("surf_rd", 5_000).len(), 0);

        // Revoking Alex clears his live pings immediately.
        sb.emit_ping("surf_rd", "alex-1", "grant:g_alex", "Alex", 0.5, 0.5, None, None, 6_000);
        assert_eq!(sb.active_pings_for("surf_rd", 6_100).len(), 1);
        sb.revoke_principal("grant:g_alex");
        assert_eq!(sb.active_pings_for("surf_rd", 6_100).len(), 0);
    }
}
