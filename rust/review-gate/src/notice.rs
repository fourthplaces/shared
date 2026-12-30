use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::types::ReviewGate;

/// Ordinal urgency tier for human reachouts (`Quiet < Normal < Urgent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NoticeUrgency {
    /// Sits calmly in the central inbox with zero active interruption.
    Quiet = 0,
    /// Standard reachout to active/originating surfaces.
    Normal = 1,
    /// High-priority interruption (e.g. `hands_on` login/2FA, urgent decision, escalation).
    Urgent = 2,
}

/// Physical locality of a delivery channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelLocality {
    /// Stays strictly on the local host (e.g. local OS banner, local terminal, local cockpit).
    LocalHost,
    /// Transmits outside the local host (e.g. Slack, push, SMTP, SMS, voice relay, webhook).
    External,
}

/// Domain-free intended recipient class for a [`HumanNotice`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "target", rename_all = "snake_case")]
pub enum NoticeAudience {
    /// Intended for the Hub Owner across their configured sinks.
    Owner,
    /// Intended strictly for one specific sink/channel target (e.g. `"slack:C123"` or `"roommate"`).
    /// Never fans out to unrelated Owner sinks.
    Targeted(String),
}

/// Pure, domain-free routing policy declared by any [`NoticeSink`] / delivery channel.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NoticePolicy {
    pub channel_id: String,
    pub locality: ChannelLocality,
    pub min_urgency: NoticeUrgency,
    #[serde(default = "default_true")]
    pub receives_owner_notices: bool,
    /// Optional allowlist of scope names (case-insensitive). `None` allows all scopes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_scopes: Option<BTreeSet<String>>,
}

fn default_true() -> bool {
    true
}

/// Deterministic delivery verdict produced by [`should_deliver`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryVerdict {
    Deliver,
    BlockedLocalOnly,
    SuppressedByUrgency,
    FilteredByScope,
    FilteredByAudience,
}

/// Pure, transport-blind human reachout envelope shared across alerts, cliffs, and [`ReviewGate`]s.
///
/// Security invariant: `action_url` is mechanically stripped of URL `#fragments` and `token=`
/// query parameters via [`sanitize_notice_url`] so bearer tokens can NEVER leak through notices.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HumanNotice {
    pub dedupe_key: String,
    pub scope: String,
    pub urgency: NoticeUrgency,
    pub title: String,
    #[serde(default)]
    pub summary: String,
    #[serde(default)]
    pub local_only: bool,
    pub audience: NoticeAudience,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gate_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action_url: Option<String>,
}

/// Mechanically strips `#...` fragments and any `token=` query parameter from a URL so bearer
/// capability tokens can never leak into alerts, logs, SSE streams, or broadcast notifications.
pub fn sanitize_notice_url(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let no_frag = trimmed.split('#').next().unwrap_or("");
    let cleaned = if let Some((base, query)) = no_frag.split_once('?') {
        let kept: Vec<&str> = query
            .split('&')
            .filter(|pair| {
                let key = pair.split('=').next().unwrap_or("").trim();
                !key.eq_ignore_ascii_case("token") && !key.is_empty()
            })
            .collect();
        if kept.is_empty() {
            base.to_string()
        } else {
            format!("{base}?{}", kept.join("&"))
        }
    } else {
        no_frag.to_string()
    };
    let final_str = cleaned.trim();
    if final_str.is_empty() {
        None
    } else {
        Some(final_str.to_string())
    }
}

impl HumanNotice {
    /// Projects any [`ReviewGate`] into a token-free [`HumanNotice`].
    pub fn from_gate(
        gate: &ReviewGate,
        urgency: NoticeUrgency,
        action_url: Option<&str>,
        local_only: bool,
        audience: NoticeAudience,
    ) -> Self {
        Self {
            dedupe_key: format!("durable-gate:{}", gate.id),
            scope: gate.scope.clone(),
            urgency,
            title: gate.title.clone(),
            summary: gate.summary.clone(),
            local_only,
            audience,
            gate_id: Some(gate.id.clone()),
            action_url: action_url.and_then(sanitize_notice_url),
        }
    }
}

/// Evaluates whether `notice` may be delivered to a sink governed by `policy`.
///
/// Order of checks is strictly fail-closed:
/// 1. `local_only` hard privacy fence (always blocks `ChannelLocality::External`).
/// 2. Audience matching (`Owner` vs `Targeted`).
/// 3. Optional scope allowlist.
/// 4. Urgency threshold (`notice.urgency >= policy.min_urgency`).
pub fn should_deliver(notice: &HumanNotice, policy: &NoticePolicy) -> DeliveryVerdict {
    if notice.local_only && policy.locality == ChannelLocality::External {
        return DeliveryVerdict::BlockedLocalOnly;
    }

    match &notice.audience {
        NoticeAudience::Owner => {
            if !policy.receives_owner_notices {
                return DeliveryVerdict::FilteredByAudience;
            }
        }
        NoticeAudience::Targeted(target) => {
            let cid = policy.channel_id.trim();
            let tgt = target.trim();
            let matched = !cid.is_empty()
                && (tgt.eq_ignore_ascii_case(cid)
                    || tgt
                        .to_ascii_lowercase()
                        .starts_with(&format!("{}:", cid.to_ascii_lowercase())));
            if !matched {
                return DeliveryVerdict::FilteredByAudience;
            }
        }
    }

    if let Some(ref allowed) = policy.allowed_scopes {
        let scope_low = notice.scope.to_ascii_lowercase();
        if !allowed.iter().any(|s| s.to_ascii_lowercase() == scope_low) {
            return DeliveryVerdict::FilteredByScope;
        }
    }

    if notice.urgency < policy.min_urgency {
        return DeliveryVerdict::SuppressedByUrgency;
    }

    DeliveryVerdict::Deliver
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_gate() -> ReviewGate {
        ReviewGate {
            id: "gate-99".into(),
            scope: "taxes".into(),
            title: "Approve filing".into(),
            summary: "2FA required".into(),
            artifacts: Vec::new(),
            inputs: Vec::new(),
            approve_label: "Approve".into(),
            cancel_label: "Cancel".into(),
            allow_revise: false,
            hands_on_only: true,
            expires_at: None,
        }
    }

    #[test]
    fn sanitize_strips_fragments_and_token_query_params() {
        assert_eq!(
            sanitize_notice_url("https://hub.example/gate/g1#token=ptz_gate_secret"),
            Some("https://hub.example/gate/g1".into())
        );
        assert_eq!(
            sanitize_notice_url("https://hub.example/gate/g1?foo=1&token=ptz_abc&bar=2#frag"),
            Some("https://hub.example/gate/g1?foo=1&bar=2".into())
        );
        assert_eq!(
            sanitize_notice_url("https://hub.example/gate/g1?token=ptz_abc"),
            Some("https://hub.example/gate/g1".into())
        );
    }

    #[test]
    fn local_only_blocks_external_even_when_urgent_and_allows_local_host() {
        let notice = HumanNotice::from_gate(
            &sample_gate(),
            NoticeUrgency::Urgent,
            Some("https://hub.local/gate/gate-99#token=ptz_gate_123"),
            true,
            NoticeAudience::Owner,
        );
        assert_eq!(
            notice.action_url.as_deref(),
            Some("https://hub.local/gate/gate-99")
        );

        let local_macos = NoticePolicy {
            channel_id: "macos".into(),
            locality: ChannelLocality::LocalHost,
            min_urgency: NoticeUrgency::Urgent,
            receives_owner_notices: true,
            allowed_scopes: None,
        };
        let ext_slack = NoticePolicy {
            channel_id: "slack".into(),
            locality: ChannelLocality::External,
            min_urgency: NoticeUrgency::Normal,
            receives_owner_notices: true,
            allowed_scopes: None,
        };
        assert_eq!(should_deliver(&notice, &local_macos), DeliveryVerdict::Deliver);
        assert_eq!(
            should_deliver(&notice, &ext_slack),
            DeliveryVerdict::BlockedLocalOnly
        );
    }

    #[test]
    fn targeted_audience_and_scope_allowlist_prevent_cross_channel_spam() {
        let mut gate = sample_gate();
        gate.scope = "work_app".into();
        let targeted = HumanNotice::from_gate(
            &gate,
            NoticeUrgency::Normal,
            Some("/gate/gate-99"),
            false,
            NoticeAudience::Targeted("slack:C_WORK".into()),
        );
        let macos = NoticePolicy {
            channel_id: "macos".into(),
            locality: ChannelLocality::LocalHost,
            min_urgency: NoticeUrgency::Normal,
            receives_owner_notices: true,
            allowed_scopes: None,
        };
        let slack_work = NoticePolicy {
            channel_id: "slack".into(),
            locality: ChannelLocality::External,
            min_urgency: NoticeUrgency::Normal,
            receives_owner_notices: true,
            allowed_scopes: Some(BTreeSet::from(["work_app".into()])),
        };
        let slack_home = NoticePolicy {
            channel_id: "slack".into(),
            locality: ChannelLocality::External,
            min_urgency: NoticeUrgency::Normal,
            receives_owner_notices: true,
            allowed_scopes: Some(BTreeSet::from(["housing".into()])),
        };

        assert_eq!(
            should_deliver(&targeted, &macos),
            DeliveryVerdict::FilteredByAudience
        );
        assert_eq!(
            should_deliver(&targeted, &slack_work),
            DeliveryVerdict::Deliver
        );
        assert_eq!(
            should_deliver(&targeted, &slack_home),
            DeliveryVerdict::FilteredByScope
        );
    }
}
