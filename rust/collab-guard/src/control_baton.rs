//! Atomic control baton (`ControlBaton`) for physically `single_driver` surfaces:
//! Remote Desktop VMs, WebRTC-projected native macOS/iOS apps, Cua sandboxes, and
//! Dotwork's shared native Live Preview runners (`surface_runner.rs`).
//!
//! Pure, synchronous, zero-`tokio`: callers pass monotonic `now_ms: u64`.
//!
//! Unified Member invariants:
//! - Any `Participant` (`Human`, `PersonalAgent`, or `ServiceAgent`) can hold the wheel.
//! - Same-principal multi-device handoff (e.g. Craig's MacBook -> Craig's iPad) transfers
//!   seamlessly without prompting "Take control".
//! - Taking control from an agent preserves `paused_agent` so one click on "Hand back"
//!   returns control to that agent cleanly.
//! - Every transfer away from an active session returns `cancel_previous_session_id` so the
//!   host can emit synthetic `pointerUp`/`keyUp` cancellation and never leave stuck drags/keys.

use serde::{Deserialize, Serialize};

use crate::proxy_identity::PrincipalKind;

/// Default human idle auto-release threshold (90 seconds) so an unattended tab never locks a room.
pub const DEFAULT_BATON_IDLE_RELEASE_MS: u64 = 90_000;

/// Active or paused participant holding a `single_driver` surface baton.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatonHolder {
    pub session_id: String,
    pub principal_id: String,
    pub label: String,
    pub kind: PrincipalKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub on_behalf_of: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub palette_slot: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity_label: Option<String>,
    pub claimed_at_ms: u64,
    pub last_input_at_ms: u64,
}

impl BatonHolder {
    pub fn is_agent(&self) -> bool {
        self.kind.is_agent()
    }
}

/// Optional attention request raised by an agent driver (e.g. sign-in, 2FA, approval).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct NeedsHumanPrompt {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub for_principal_id: Option<String>,
    pub reason: String,
    pub since_ms: u64,
}

/// Wire-serializable snapshot broadcast to all viewers of a `single_driver` surface.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatonSnapshot {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub holder: Option<BatonHolder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused_agent: Option<BatonHolder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub needs_human: Option<NeedsHumanPrompt>,
    pub epoch: u64,
}

/// Outcome of a baton state transition.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatonTransfer {
    pub snapshot: BatonSnapshot,
    /// Previous session whose active pointer drags / modifier keys should be synthetically released.
    pub cancel_previous_session_id: Option<String>,
    /// True when the same principal moved control across its own devices (e.g. Mac -> iPad).
    pub seamless_self_handoff: bool,
}

/// Pure, monotonic-clock control baton for one `single_driver` surface.
#[derive(Debug, Clone)]
pub struct ControlBaton {
    idle_release_ms: u64,
    holder: Option<BatonHolder>,
    paused_agent: Option<BatonHolder>,
    needs_human: Option<NeedsHumanPrompt>,
    epoch: u64,
}

impl Default for ControlBaton {
    fn default() -> Self {
        Self::new(DEFAULT_BATON_IDLE_RELEASE_MS)
    }
}

impl ControlBaton {
    pub fn new(idle_release_ms: u64) -> Self {
        Self {
            idle_release_ms: idle_release_ms.max(1_000),
            holder: None,
            paused_agent: None,
            needs_human: None,
            epoch: 0,
        }
    }

    pub fn snapshot(&self) -> BatonSnapshot {
        BatonSnapshot {
            holder: self.holder.clone(),
            paused_agent: self.paused_agent.clone(),
            needs_human: self.needs_human.clone(),
            epoch: self.epoch,
        }
    }

    pub fn holder(&self) -> Option<&BatonHolder> {
        self.holder.as_ref()
    }

    /// Returns true if `session_id` currently holds the baton (or may seamlessly auto-claim
    /// because the baton is idle or already held by the same `principal_id`).
    pub fn can_drive_immediately(&self, session_id: &str, principal_id: &str) -> bool {
        match &self.holder {
            None => true,
            Some(h) => h.session_id == session_id || h.principal_id == principal_id,
        }
    }

    /// Atomically claims the baton for `next_holder`.
    pub fn claim(&mut self, mut next_holder: BatonHolder, now_ms: u64) -> BatonTransfer {
        next_holder.claimed_at_ms = now_ms;
        next_holder.last_input_at_ms = now_ms;

        // Idempotent refresh by the same session.
        if let Some(cur) = self.holder.as_mut() {
            if cur.session_id == next_holder.session_id {
                cur.label = next_holder.label;
                cur.palette_slot = next_holder.palette_slot;
                cur.activity_label = next_holder.activity_label;
                cur.last_input_at_ms = now_ms;
                return BatonTransfer {
                    snapshot: self.snapshot(),
                    cancel_previous_session_id: None,
                    seamless_self_handoff: false,
                };
            }
        }

        let prev = self.holder.take();
        let seamless_self_handoff = prev
            .as_ref()
            .is_some_and(|p| p.principal_id == next_holder.principal_id);
        let cancel_previous_session_id = prev.as_ref().map(|p| p.session_id.clone());

        if let Some(prev_holder) = prev {
            if prev_holder.is_agent() && !next_holder.is_agent() {
                // Human took over from an agent: remember the agent for one-click Hand Back.
                self.paused_agent = Some(prev_holder);
            } else if next_holder.is_agent() {
                // An agent is now actively driving; clear any older paused agent.
                self.paused_agent = None;
            } else if !seamless_self_handoff {
                // Human-to-human takeover does not steal a paused-agent slot unless already none.
                self.paused_agent = None;
            }
        }

        if !next_holder.is_agent() {
            // Once a human steps in, clear the "needs human" prompt.
            self.needs_human = None;
        }

        self.holder = Some(next_holder);
        self.epoch = self.epoch.saturating_add(1);

        BatonTransfer {
            snapshot: self.snapshot(),
            cancel_previous_session_id,
            seamless_self_handoff,
        }
    }

    /// Records live input from `session_id`. Returns `true` iff `session_id` is the active holder.
    /// Non-holders MUST have their raw pointer/key/resize frames dropped by the host/runner.
    pub fn touch_input(&mut self, session_id: &str, now_ms: u64) -> bool {
        let Some(cur) = self.holder.as_mut() else {
            return false;
        };
        if cur.session_id != session_id {
            return false;
        }
        cur.last_input_at_ms = now_ms;
        true
    }

    /// Updates the active holder's short activity label (e.g. `"Signing in"` or `"Testing checkout"`).
    pub fn set_activity_label(&mut self, session_id: &str, label: Option<String>, now_ms: u64) -> bool {
        let Some(cur) = self.holder.as_mut() else {
            return false;
        };
        if cur.session_id != session_id {
            return false;
        }
        cur.activity_label = label
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        cur.last_input_at_ms = now_ms;
        self.epoch = self.epoch.saturating_add(1);
        true
    }

    /// Raises or clears a "needs human" prompt strictly from the active agent driver.
    pub fn set_needs_human(
        &mut self,
        agent_session_id: &str,
        for_principal_id: Option<String>,
        reason: Option<String>,
        now_ms: u64,
    ) -> bool {
        let is_active_agent = self
            .holder
            .as_ref()
            .is_some_and(|h| h.session_id == agent_session_id && h.is_agent());
        if !is_active_agent {
            return false;
        }
        self.needs_human = reason
            .map(|r| r.trim().to_string())
            .filter(|r| !r.is_empty())
            .map(|r| NeedsHumanPrompt {
                for_principal_id: for_principal_id
                    .map(|p| p.trim().to_string())
                    .filter(|p| !p.is_empty()),
                reason: r,
                since_ms: now_ms,
            });
        self.epoch = self.epoch.saturating_add(1);
        true
    }

    /// Releases control cleanly if `session_id` is the current holder.
    pub fn release(&mut self, session_id: &str) -> Option<BatonTransfer> {
        let is_holder = self
            .holder
            .as_ref()
            .is_some_and(|h| h.session_id == session_id);
        if !is_holder {
            return None;
        }
        let prev = self.holder.take();
        self.needs_human = None;
        self.epoch = self.epoch.saturating_add(1);
        Some(BatonTransfer {
            snapshot: self.snapshot(),
            cancel_previous_session_id: prev.map(|p| p.session_id),
            seamless_self_handoff: false,
        })
    }

    /// Hands control back from the current human holder to the paused agent (if one exists).
    pub fn handback(&mut self, session_id: &str, now_ms: u64) -> Option<BatonTransfer> {
        let is_holder = self
            .holder
            .as_ref()
            .is_some_and(|h| h.session_id == session_id);
        if !is_holder {
            return None;
        }
        let mut agent = self.paused_agent.take()?;
        let prev = self.holder.take();
        agent.claimed_at_ms = now_ms;
        agent.last_input_at_ms = now_ms;
        self.needs_human = None;
        self.holder = Some(agent);
        self.epoch = self.epoch.saturating_add(1);
        Some(BatonTransfer {
            snapshot: self.snapshot(),
            cancel_previous_session_id: prev.map(|p| p.session_id),
            seamless_self_handoff: false,
        })
    }

    /// Releases the baton (or clears a paused agent) when `session_id` disconnects.
    pub fn on_disconnect(&mut self, session_id: &str) -> Option<BatonTransfer> {
        let mut changed = false;
        let mut cancel_sid = None;
        if self
            .holder
            .as_ref()
            .is_some_and(|h| h.session_id == session_id)
        {
            cancel_sid = self.holder.take().map(|h| h.session_id);
            self.needs_human = None;
            changed = true;
        }
        if self
            .paused_agent
            .as_ref()
            .is_some_and(|a| a.session_id == session_id)
        {
            self.paused_agent = None;
            changed = true;
        }
        if !changed {
            return None;
        }
        self.epoch = self.epoch.saturating_add(1);
        Some(BatonTransfer {
            snapshot: self.snapshot(),
            cancel_previous_session_id: cancel_sid,
            seamless_self_handoff: false,
        })
    }

    /// Immediately revokes control held by `principal_id` OR any `PersonalAgent` acting
    /// `on_behalf_of` `principal_id` (matching Omono's same-tx cascade revocation invariant).
    /// `ServiceAgent`s owned by the room (`on_behalf_of == None`) survive teammate departure.
    pub fn revoke_principal(&mut self, principal_id: &str) -> Option<BatonTransfer> {
        let matches = |h: &BatonHolder| {
            h.principal_id == principal_id
                || (h.kind == PrincipalKind::PersonalAgent
                    && h.on_behalf_of.as_deref() == Some(principal_id))
        };
        let mut changed = false;
        let mut cancel_sid = None;
        if self.holder.as_ref().is_some_and(matches) {
            cancel_sid = self.holder.take().map(|h| h.session_id);
            self.needs_human = None;
            changed = true;
        }
        if self.paused_agent.as_ref().is_some_and(matches) {
            self.paused_agent = None;
            changed = true;
        }
        if !changed {
            return None;
        }
        self.epoch = self.epoch.saturating_add(1);
        Some(BatonTransfer {
            snapshot: self.snapshot(),
            cancel_previous_session_id: cancel_sid,
            seamless_self_handoff: false,
        })
    }

    /// Auto-releases an idle human holder once `idle_release_ms` elapses without input.
    pub fn sweep(&mut self, now_ms: u64) -> Option<BatonTransfer> {
        let should_release = self.holder.as_ref().is_some_and(|h| {
            !h.is_agent() && now_ms.saturating_sub(h.last_input_at_ms) >= self.idle_release_ms
        });
        if !should_release {
            return None;
        }
        let prev = self.holder.take();
        self.epoch = self.epoch.saturating_add(1);
        Some(BatonTransfer {
            snapshot: self.snapshot(),
            cancel_previous_session_id: prev.map(|p| p.session_id),
            seamless_self_handoff: false,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn human_holder(sid: &str, pid: &str, label: &str) -> BatonHolder {
        BatonHolder {
            session_id: sid.into(),
            principal_id: pid.into(),
            label: label.into(),
            kind: PrincipalKind::Human,
            on_behalf_of: None,
            palette_slot: Some(0),
            activity_label: None,
            claimed_at_ms: 0,
            last_input_at_ms: 0,
        }
    }

    fn personal_agent_holder(sid: &str, pid: &str, owner: &str, label: &str) -> BatonHolder {
        BatonHolder {
            session_id: sid.into(),
            principal_id: pid.into(),
            label: label.into(),
            kind: PrincipalKind::PersonalAgent,
            on_behalf_of: Some(owner.into()),
            palette_slot: Some(3),
            activity_label: Some("Running browser check".into()),
            claimed_at_ms: 0,
            last_input_at_ms: 0,
        }
    }

    fn service_agent_holder(sid: &str, pid: &str, label: &str) -> BatonHolder {
        BatonHolder {
            session_id: sid.into(),
            principal_id: pid.into(),
            label: label.into(),
            kind: PrincipalKind::ServiceAgent,
            on_behalf_of: None,
            palette_slot: Some(2),
            activity_label: Some("Board reviewer".into()),
            claimed_at_ms: 0,
            last_input_at_ms: 0,
        }
    }

    #[test]
    fn agent_to_human_takeover_and_handback_and_self_handoff() {
        let mut baton = ControlBaton::new(10_000);

        // 1. Agent claims idle baton and raises needs_human.
        let t1 = baton.claim(service_agent_holder("s-alien", "agent:n1", "@alien"), 1_000);
        assert_eq!(t1.cancel_previous_session_id, None);
        assert!(baton.set_needs_human(
            "s-alien",
            Some("local".into()),
            Some("Sign in required".into()),
            1_100
        ));
        assert!(baton.touch_input("s-alien", 1_200));
        assert!(!baton.touch_input("s-alex", 1_200));

        // 2. Craig takes over on Mac -> agent is remembered as paused_agent; needs_human clears.
        let t2 = baton.claim(human_holder("s-craig-mac", "local", "Craig"), 2_000);
        assert_eq!(t2.cancel_previous_session_id.as_deref(), Some("s-alien"));
        assert!(!t2.seamless_self_handoff);
        assert_eq!(
            t2.snapshot.paused_agent.as_ref().map(|a| a.session_id.as_str()),
            Some("s-alien")
        );
        assert_eq!(t2.snapshot.needs_human, None);

        // 3. Craig taps on his iPad -> seamless self-handoff preserves paused_agent!
        assert!(baton.can_drive_immediately("s-craig-ipad", "local"));
        assert!(!baton.can_drive_immediately("s-alex", "grant:g_alex"));
        let t3 = baton.claim(human_holder("s-craig-ipad", "local", "Craig"), 3_000);
        assert!(t3.seamless_self_handoff);
        assert_eq!(t3.cancel_previous_session_id.as_deref(), Some("s-craig-mac"));
        assert_eq!(
            t3.snapshot.paused_agent.as_ref().map(|a| a.session_id.as_str()),
            Some("s-alien")
        );

        // 4. Craig clicks Hand back -> @alien resumes seamlessly.
        let Some(t4) = baton.handback("s-craig-ipad", 4_000) else {
            panic!("expected handback to resume paused agent");
        };
        assert_eq!(
            t4.snapshot.holder.as_ref().map(|h| h.session_id.as_str()),
            Some("s-alien")
        );
        assert_eq!(t4.snapshot.paused_agent, None);
    }

    #[test]
    fn revocation_cascades_to_personal_agent_but_preserves_service_agent_and_idle_sweeps() {
        let mut baton = ControlBaton::new(5_000);

        // PersonalAgent owned by Alex is driving.
        baton.claim(
            personal_agent_holder("s-alex-claude", "agent:a1", "grant:g_alex", "Claude"),
            1_000,
        );
        let Some(revoked) = baton.revoke_principal("grant:g_alex") else {
            panic!("revoking Alex MUST cascade to Alex's PersonalAgent");
        };
        assert_eq!(revoked.cancel_previous_session_id.as_deref(), Some("s-alex-claude"));
        assert_eq!(baton.holder(), None);

        // ServiceAgent owned by the room survives Alex leaving!
        baton.claim(service_agent_holder("s-room-bot", "agent:room1", "@scout"), 2_000);
        assert_eq!(baton.revoke_principal("grant:g_alex"), None);
        assert_eq!(baton.holder().map(|h| h.session_id.as_str()), Some("s-room-bot"));

        // Idle sweep releases unattended human holders after idle_release_ms.
        baton.claim(human_holder("s-craig", "local", "Craig"), 3_000);
        assert_eq!(baton.sweep(7_999), None);
        let Some(expired) = baton.sweep(8_000) else {
            panic!("expected idle sweep at 8_000");
        };
        assert_eq!(expired.cancel_previous_session_id.as_deref(), Some("s-craig"));
        assert_eq!(baton.holder(), None);
    }
}
