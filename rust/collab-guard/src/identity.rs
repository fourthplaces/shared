//! Compile-time proof-token identity and cascade-revocation chain (Omono pattern):
//!
//! `RevocationSwitch::mint_grant` → [`VerifiedGrant`] → [`Principal::from_grant`] → [`Principal::delegate`].
//!
//! - All identity fields are private: route handlers cannot spoof or hand-construct a
//!   [`VerifiedGrant`] or [`Principal`] outside the auth boundary.
//! - Delegating a principal (`Principal::delegate`) automatically clones the parent's
//!   [`RevocationSignal`] and anchors `on_behalf_of` to the root `grant_id`, so revoking a human
//!   grant fires revocation on every delegated agent / MCP session instantaneously.
//! - [`Principal::cursor_reader`] binds `live-view` cursors strictly to the caller's exact
//!   `grant_id`, preventing revoke-then-re-invite cursor reuse.

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

/// Provenance badge attested strictly by the transport/auth boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalBadge {
    Local,
    Guest,
    Delegated,
    System,
}

/// Cloneable receiver that flips to `true` the instant the originating grant is revoked.
#[derive(Debug, Clone)]
pub struct RevocationSignal {
    rx: watch::Receiver<bool>,
}

impl RevocationSignal {
    pub fn is_revoked(&self) -> bool {
        *self.rx.borrow()
    }

    /// Resolves as soon as the signal flips to `true` (or the switch is dropped).
    pub async fn revoked(&mut self) {
        if *self.rx.borrow() {
            return;
        }
        loop {
            match self.rx.changed().await {
                Ok(()) if *self.rx.borrow() => return,
                Ok(()) => continue,
                Err(_) => return,
            }
        }
    }

    /// Exposes a cloned `watch::Receiver<bool>` for direct `tokio::select!` integration.
    pub fn watch_receiver(&self) -> watch::Receiver<bool> {
        self.rx.clone()
    }
}

/// Server-held revocation trigger paired with a grant. Firing `revoke()` notifies every
/// [`VerifiedGrant`], [`Principal`], delegated agent, and live stream anchored to this switch.
#[derive(Debug)]
pub struct RevocationSwitch {
    tx: watch::Sender<bool>,
}

impl Default for RevocationSwitch {
    fn default() -> Self {
        Self::new()
    }
}

impl RevocationSwitch {
    pub fn new() -> Self {
        let (tx, _) = watch::channel(false);
        Self { tx }
    }

    pub fn signal(&self) -> RevocationSignal {
        RevocationSignal {
            rx: self.tx.subscribe(),
        }
    }

    pub fn is_revoked(&self) -> bool {
        *self.tx.borrow()
    }

    pub fn revoke(&self) {
        self.tx.send_replace(true);
    }

    /// Mints a compile-time proof token bound to this revocation switch.
    /// Returns `None` if this switch has already been revoked.
    pub fn mint_grant<R: Copy>(
        &self,
        grant_id: impl Into<String>,
        label: impl Into<String>,
        role: R,
    ) -> Option<VerifiedGrant<R>> {
        if self.is_revoked() {
            return None;
        }
        Some(VerifiedGrant {
            grant_id: grant_id.into(),
            label: label.into(),
            role,
            revoke: self.signal(),
        })
    }
}

/// Compile-time proof token that a caller presented a valid, unrevoked grant credential.
/// Private fields guarantee it can only be minted via [`RevocationSwitch::mint_grant`].
#[derive(Debug, Clone)]
pub struct VerifiedGrant<R: Copy> {
    grant_id: String,
    label: String,
    role: R,
    revoke: RevocationSignal,
}

impl<R: Copy> VerifiedGrant<R> {
    pub fn grant_id(&self) -> &str {
        &self.grant_id
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn role(&self) -> R {
        self.role
    }

    pub fn is_revoked(&self) -> bool {
        self.revoke.is_revoked()
    }

    pub fn revocation_signal(&self) -> RevocationSignal {
        self.revoke.clone()
    }
}

/// Accountable, transport-attested identity with automatic cascade-revocation inheritance.
#[derive(Debug, Clone)]
pub struct Principal<R: Copy> {
    id: String,
    role: R,
    label: String,
    badge: PrincipalBadge,
    on_behalf_of_grant: Option<String>,
    revoke: Option<RevocationSignal>,
}

impl<R: Copy> Principal<R> {
    /// Mints the canonical local Host principal (`id = "human"`).
    pub fn local_host(role: R, label: impl Into<String>) -> Self {
        let raw = label.into();
        let trimmed = raw.trim();
        Self {
            id: "human".to_string(),
            role,
            label: if trimmed.is_empty() {
                "Host".to_string()
            } else {
                trimmed.to_string()
            },
            badge: PrincipalBadge::Local,
            on_behalf_of_grant: None,
            revoke: None,
        }
    }

    /// Mints an internal daemon/system principal (`id = "system"`).
    pub fn system(role: R, label: impl Into<String>) -> Self {
        Self {
            id: "system".to_string(),
            role,
            label: label.into(),
            badge: PrincipalBadge::System,
            on_behalf_of_grant: None,
            revoke: None,
        }
    }

    /// Derives a guest/co-host principal strictly from a [`VerifiedGrant`].
    pub fn from_grant(grant: &VerifiedGrant<R>) -> Self {
        Self {
            id: grant.grant_id.clone(),
            role: grant.role,
            label: grant.label.clone(),
            badge: PrincipalBadge::Guest,
            on_behalf_of_grant: Some(grant.grant_id.clone()),
            revoke: Some(grant.revoke.clone()),
        }
    }

    /// Mints a delegated principal (e.g. an agent dot or MCP session) acting on behalf of `parent`.
    /// Inherits `parent`'s revocation signal and root `grant_id` so revoking the human cascades
    /// instantaneously to every descendant delegate.
    pub fn delegate(
        parent: &Self,
        delegate_id: impl Into<String>,
        role: R,
        label: impl Into<String>,
    ) -> Self {
        Self {
            id: delegate_id.into(),
            role,
            label: label.into(),
            badge: PrincipalBadge::Delegated,
            on_behalf_of_grant: parent.on_behalf_of_grant.clone(),
            revoke: parent.revoke.clone(),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn role(&self) -> R {
        self.role
    }

    pub fn label(&self) -> &str {
        &self.label
    }

    pub fn badge(&self) -> PrincipalBadge {
        self.badge
    }

    pub fn is_local_host(&self) -> bool {
        matches!(self.badge, PrincipalBadge::Local | PrincipalBadge::System)
    }

    pub fn is_delegated(&self) -> bool {
        self.badge == PrincipalBadge::Delegated
    }

    /// Root `grant_id` this principal (or its delegating human) was authenticated under, if any.
    pub fn grant_id(&self) -> Option<&str> {
        self.on_behalf_of_grant.as_deref()
    }

    pub fn is_revoked(&self) -> bool {
        self.revoke.as_ref().is_some_and(RevocationSignal::is_revoked)
    }

    pub fn revocation_signal(&self) -> Option<RevocationSignal> {
        self.revoke.clone()
    }

    /// Canonical `live-view` `Binding.reader` string bound to this principal's exact grant.
    /// Guarantees a revoked-then-re-invited guest can never resume a pre-revocation cursor.
    pub fn cursor_reader(&self) -> String {
        match self.badge {
            PrincipalBadge::Local => "local".to_string(),
            PrincipalBadge::System => "system".to_string(),
            PrincipalBadge::Guest => format!("grant:{}", self.id),
            PrincipalBadge::Delegated => match &self.on_behalf_of_grant {
                Some(gid) => format!("delegate:{}@{gid}", self.id),
                None => format!("delegate:{}", self.id),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    enum Role {
        Host,
        Guest,
        Agent,
    }

    #[test]
    fn revoking_human_grant_cascades_to_delegated_agents_and_binds_cursors() {
        let host = Principal::local_host(Role::Host, "Craig");
        assert!(host.is_local_host());
        assert_eq!(host.cursor_reader(), "local");
        assert!(!host.is_revoked());

        let switch = RevocationSwitch::new();
        let Some(grant) = switch.mint_grant("grant-alex-1", "Alex", Role::Guest) else {
            panic!("mint grant");
        };
        let alex = Principal::from_grant(&grant);
        let agent = Principal::delegate(&alex, "agent:node-7", Role::Agent, "@designer");
        let child_agent = Principal::delegate(&agent, "agent:node-8", Role::Agent, "@helper");

        assert_eq!(alex.cursor_reader(), "grant:grant-alex-1");
        assert_eq!(agent.cursor_reader(), "delegate:agent:node-7@grant-alex-1");
        assert_eq!(child_agent.grant_id(), Some("grant-alex-1"));
        assert!(!alex.is_revoked());
        assert!(!agent.is_revoked());
        assert!(!child_agent.is_revoked());

        // Single atomic revoke flips human + agent + grandchild agent simultaneously!
        switch.revoke();
        assert!(grant.is_revoked());
        assert!(alex.is_revoked());
        assert!(agent.is_revoked());
        assert!(child_agent.is_revoked());
        assert!(switch.mint_grant("grant-alex-1", "Alex", Role::Guest).is_none());
    }
}
