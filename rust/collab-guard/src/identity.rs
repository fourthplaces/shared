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

use std::future::Future;
use std::pin::Pin;
use std::task::Poll;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use tokio::sync::watch;

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Provenance badge attested strictly by the transport/auth boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PrincipalBadge {
    Local,
    Guest,
    Delegated,
    System,
}

/// Cloneable receiver that flips to `true` the instant ANY underlying originating grant/device
/// switch is revoked, OR crosses its earliest `expires_at_ms` deadline.
#[derive(Debug, Clone)]
pub struct RevocationSignal {
    primary: watch::Receiver<bool>,
    aux: Vec<watch::Receiver<bool>>,
    expires_at_ms: Option<u64>,
}

fn min_opt(a: Option<u64>, b: Option<u64>) -> Option<u64> {
    match (a, b) {
        (Some(x), Some(y)) => Some(x.min(y)),
        (Some(x), None) | (None, Some(x)) => Some(x),
        (None, None) => None,
    }
}

async fn watch_wait_revoked(rx: &mut watch::Receiver<bool>) {
    if *rx.borrow() {
        return;
    }
    loop {
        match rx.changed().await {
            Ok(()) if *rx.borrow() => return,
            Ok(()) => continue,
            Err(_) => return,
        }
    }
}

impl RevocationSignal {
    /// Combines this signal with `other` so the resulting signal fires on the FIRST revocation
    /// or earliest expiration of ANY constituent switch across arbitrary chaining
    /// (`a.combine(&b).combine(&c)...`), preserving composite subject + device + scope-grant
    /// dependencies through [`VerifiedGrant`], [`Principal::delegate`], and `fenced_stream`.
    pub fn combine(&self, other: &Self) -> Self {
        let mut aux = Vec::with_capacity(self.aux.len() + 1 + other.aux.len());
        aux.extend(self.aux.iter().cloned());
        aux.push(other.primary.clone());
        aux.extend(other.aux.iter().cloned());
        Self {
            primary: self.primary.clone(),
            aux,
            expires_at_ms: min_opt(self.expires_at_ms, other.expires_at_ms),
        }
    }

    pub fn expires_at_ms(&self) -> Option<u64> {
        self.expires_at_ms
    }

    pub fn is_revoked_at(&self, now_ms: u64) -> bool {
        *self.primary.borrow()
            || self.aux.iter().any(|rx| *rx.borrow())
            || self.expires_at_ms.is_some_and(|exp| now_ms >= exp)
    }

    pub fn is_revoked(&self) -> bool {
        self.is_revoked_at(current_unix_ms())
    }

    /// Resolves as soon as ANY underlying switch flips to `true`, ANY switch is dropped,
    /// OR the earliest `expires_at_ms` deadline arrives (waking idle streams immediately).
    pub async fn revoked(&mut self) {
        if self.is_revoked() {
            return;
        }
        let expires_at_ms = self.expires_at_ms;
        let mut waiters: Vec<Pin<Box<dyn Future<Output = ()> + Send + '_>>> =
            Vec::with_capacity(1 + self.aux.len());
        waiters.push(Box::pin(watch_wait_revoked(&mut self.primary)));
        for rx in &mut self.aux {
            waiters.push(Box::pin(watch_wait_revoked(rx)));
        }

        let wait_any_watch = std::future::poll_fn(|cx| {
            for waiter in &mut waiters {
                if waiter.as_mut().poll(cx).is_ready() {
                    return Poll::Ready(());
                }
            }
            Poll::Pending
        });

        let wait_expiry = async {
            match expires_at_ms {
                None => std::future::pending::<()>().await,
                Some(exp) => loop {
                    let now = current_unix_ms();
                    if now >= exp {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(exp.saturating_sub(now))).await;
                },
            }
        };

        tokio::select! {
            biased;
            () = wait_any_watch => {}
            () = wait_expiry => {}
        }
    }

    /// Exposes a cloned `watch::Receiver<bool>` for the primary switch.
    pub fn watch_receiver(&self) -> watch::Receiver<bool> {
        self.primary.clone()
    }

    /// Exposes cloned `watch::Receiver<bool>` handles for every constituent switch in this signal.
    pub fn watch_receivers(&self) -> Vec<watch::Receiver<bool>> {
        let mut all = Vec::with_capacity(1 + self.aux.len());
        all.push(self.primary.clone());
        all.extend(self.aux.iter().cloned());
        all
    }
}

/// Server-held revocation trigger paired with a grant (and optional wall-clock expiration).
/// Firing `revoke()`—or reaching `expires_at_ms`—notifies every [`VerifiedGrant`], [`Principal`],
/// delegated agent, and live stream anchored to this switch.
#[derive(Debug)]
pub struct RevocationSwitch {
    tx: watch::Sender<bool>,
    expires_at_ms: Option<u64>,
}

impl Default for RevocationSwitch {
    fn default() -> Self {
        Self::new()
    }
}

impl RevocationSwitch {
    pub fn new() -> Self {
        Self::with_expiry(None)
    }

    pub fn with_expiry(expires_at_ms: Option<u64>) -> Self {
        let (tx, _) = watch::channel(false);
        Self { tx, expires_at_ms }
    }

    pub fn expires_at_ms(&self) -> Option<u64> {
        self.expires_at_ms
    }

    pub fn signal(&self) -> RevocationSignal {
        RevocationSignal {
            primary: self.tx.subscribe(),
            aux: Vec::new(),
            expires_at_ms: self.expires_at_ms,
        }
    }

    pub fn is_revoked_at(&self, now_ms: u64) -> bool {
        *self.tx.borrow() || self.expires_at_ms.is_some_and(|exp| now_ms >= exp)
    }

    pub fn is_revoked(&self) -> bool {
        self.is_revoked_at(current_unix_ms())
    }

    pub fn revoke(&self) {
        self.tx.send_replace(true);
    }

    /// Mints a compile-time proof token bound to a pre-composed [`RevocationSignal`] (for example,
    /// combining subject + device + scope-grant switches so revoking or expiring ANY constituent
    /// immediately terminates the token and all delegated streams).
    pub fn mint_grant_with_signal_at<R: Copy>(
        signal: RevocationSignal,
        grant_id: impl Into<String>,
        label: impl Into<String>,
        role: R,
        now_ms: u64,
    ) -> Option<VerifiedGrant<R>> {
        if signal.is_revoked_at(now_ms) {
            return None;
        }
        Some(VerifiedGrant {
            grant_id: grant_id.into(),
            label: label.into(),
            role,
            revoke: signal,
        })
    }

    /// Mints a compile-time proof token bound to BOTH `self` AND an auxiliary [`RevocationSwitch`]
    /// (for example, binding a scope grant to the authenticating device's switch so revoking or
    /// expiring either immediately terminates the token and all delegated streams).
    pub fn mint_grant_bound_at<R: Copy>(
        &self,
        auxiliary: &RevocationSwitch,
        grant_id: impl Into<String>,
        label: impl Into<String>,
        role: R,
        now_ms: u64,
    ) -> Option<VerifiedGrant<R>> {
        Self::mint_grant_with_signal_at(
            self.signal().combine(&auxiliary.signal()),
            grant_id,
            label,
            role,
            now_ms,
        )
    }

    /// Mints a compile-time proof token bound to this revocation switch and its expiration.
    /// Returns `None` if this switch has already been revoked or expired at `now_ms`.
    pub fn mint_grant_at<R: Copy>(
        &self,
        grant_id: impl Into<String>,
        label: impl Into<String>,
        role: R,
        now_ms: u64,
    ) -> Option<VerifiedGrant<R>> {
        if self.is_revoked_at(now_ms) {
            return None;
        }
        Some(VerifiedGrant {
            grant_id: grant_id.into(),
            label: label.into(),
            role,
            revoke: self.signal(),
        })
    }

    /// Mints a compile-time proof token bound to this revocation switch at the current wall clock.
    /// Returns `None` if this switch has already been revoked or expired.
    pub fn mint_grant<R: Copy>(
        &self,
        grant_id: impl Into<String>,
        label: impl Into<String>,
        role: R,
    ) -> Option<VerifiedGrant<R>> {
        self.mint_grant_at(grant_id, label, role, current_unix_ms())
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

    pub fn is_revoked_at(&self, now_ms: u64) -> bool {
        self.revoke.is_revoked_at(now_ms)
    }

    pub fn expires_at_ms(&self) -> Option<u64> {
        self.revoke.expires_at_ms()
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

    #[tokio::test]
    async fn combine_preserves_three_or_more_switches_sync_and_async() {
        let subject_sw = RevocationSwitch::new();
        let device_sw = RevocationSwitch::new();
        let grant_sw = RevocationSwitch::new();
        let mut combined = subject_sw
            .signal()
            .combine(&device_sw.signal())
            .combine(&grant_sw.signal());
        assert_eq!(combined.watch_receivers().len(), 3);
        assert!(!combined.is_revoked());

        let waiter = tokio::spawn(async move {
            combined.revoked().await;
            combined.is_revoked()
        });
        tokio::task::yield_now().await;
        // Revoking the MIDDLE switch (`device_sw`) must wake the 3-way combined signal!
        device_sw.revoke();
        let Ok(Ok(revoked)) = tokio::time::timeout(Duration::from_secs(1), waiter).await else {
            panic!("3-way combined signal must wake immediately");
        };
        assert!(revoked);
    }
}
