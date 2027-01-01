//! `outbound-policy`: pure zero-I/O outbound action classification (`Read`/`Prep`/`Commit`),
//! fail-closed commit-gate authorization (`Approve`/`HandsOn`), timezone-aware quiet-hours &
//! rate-limit evaluation, and the canonical crossing legal-edges state machine.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Canonical risk tier for any external or side-effecting action.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionClass {
    /// Pure observation with no external mutation.
    Read,
    /// Local or reversible draft/preparation with no irreversible external side effect.
    Prep,
    /// Irreversible external mutation or outbound delivery (messages, PR merges, deploys).
    Commit,
}

impl ActionClass {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Prep => "prep",
            Self::Commit => "commit",
        }
    }
}

/// Human-in-the-loop gate required before any [`ActionClass::Commit`] may execute.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CommitGate {
    /// Commit may execute only after explicit verified human approval.
    Approve,
    /// Human must perform the commit directly; autonomous execution is unconditionally refused.
    HandsOn,
}

/// Denial returned by [`authorize_action`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutboundDenial {
    ClassNotAllowed { requested: ActionClass },
    CommitGateMissing,
    HandsOnRequired,
    ApprovalRequired,
}

impl fmt::Display for OutboundDenial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClassNotAllowed { requested } => {
                write!(
                    f,
                    "action class `{}` is not permitted by this grant",
                    requested.as_str()
                )
            }
            Self::CommitGateMissing => {
                write!(f, "commit action denied: no commit_gate configured")
            }
            Self::HandsOnRequired => {
                write!(
                    f,
                    "commit action denied: commit_gate=hands_on forbids autonomous execution"
                )
            }
            Self::ApprovalRequired => {
                write!(
                    f,
                    "commit action denied: commit_gate=approve requires verified human approval"
                )
            }
        }
    }
}

impl std::error::Error for OutboundDenial {}

/// Evaluates whether `requested` may execute under `allowed_classes` and `commit_gate`.
///
/// Strictly fail-closed:
/// - An empty `allowed_classes` denies every action.
/// - [`ActionClass::Commit`] requires `Some(CommitGate::Approve)` AND `has_verified_approval == true`.
/// - [`CommitGate::HandsOn`] ALWAYS denies autonomous commit, even if `has_verified_approval == true`.
pub fn authorize_action(
    requested: ActionClass,
    allowed_classes: &[ActionClass],
    commit_gate: Option<CommitGate>,
    has_verified_approval: bool,
) -> Result<(), OutboundDenial> {
    if !allowed_classes.contains(&requested) {
        return Err(OutboundDenial::ClassNotAllowed { requested });
    }
    if requested == ActionClass::Commit {
        match commit_gate {
            None => return Err(OutboundDenial::CommitGateMissing),
            Some(CommitGate::HandsOn) => return Err(OutboundDenial::HandsOnRequired),
            Some(CommitGate::Approve) => {
                if !has_verified_approval {
                    return Err(OutboundDenial::ApprovalRequired);
                }
            }
        }
    }
    Ok(())
}

/// Daily quiet-hours window in a fixed UTC offset timezone (`[start_minute, end_minute)`).
///
/// Supports both daytime windows (`start_minute < end_minute`) and overnight windows wrapping
/// past local midnight (`start_minute > end_minute`, e.g. `22:00` = `1320` to `07:00` = `420`).
/// Construction and deserialization strictly validate invariants so malformed persisted config
/// fails closed rather than silently disabling quiet hours.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "RawQuietHours")]
pub struct QuietHours {
    /// Minutes since local midnight (`0..1440`).
    start_minute: u16,
    /// Minutes since local midnight (`0..1440`).
    end_minute: u16,
    /// Fixed timezone offset from UTC in minutes (`-720..=840`, e.g. `-480` for UTC-8).
    utc_offset_minutes: i16,
}

#[derive(Deserialize)]
struct RawQuietHours {
    start_minute: u16,
    end_minute: u16,
    utc_offset_minutes: i16,
}

impl TryFrom<RawQuietHours> for QuietHours {
    type Error = &'static str;

    fn try_from(raw: RawQuietHours) -> Result<Self, Self::Error> {
        Self::new(raw.start_minute, raw.end_minute, raw.utc_offset_minutes)
            .ok_or("invalid quiet_hours: start/end must be in 0..1440, start != end, utc_offset_minutes in -720..=840")
    }
}

impl QuietHours {
    /// Constructs a validated [`QuietHours`] window, returning `None` if minutes are out of
    /// range (`>= 1440`), `start_minute == end_minute`, or `utc_offset_minutes` is outside
    /// `-720..=840`.
    pub const fn new(start_minute: u16, end_minute: u16, utc_offset_minutes: i16) -> Option<Self> {
        if start_minute >= 1440
            || end_minute >= 1440
            || start_minute == end_minute
            || utc_offset_minutes < -720
            || utc_offset_minutes > 840
        {
            return None;
        }
        Some(Self {
            start_minute,
            end_minute,
            utc_offset_minutes,
        })
    }

    pub const fn start_minute(&self) -> u16 {
        self.start_minute
    }

    pub const fn end_minute(&self) -> u16 {
        self.end_minute
    }

    pub const fn utc_offset_minutes(&self) -> i16 {
        self.utc_offset_minutes
    }

    const fn is_valid(&self) -> bool {
        self.start_minute < 1440
            && self.end_minute < 1440
            && self.start_minute != self.end_minute
            && self.utc_offset_minutes >= -720
            && self.utc_offset_minutes <= 840
    }

    /// Returns the local second-of-day (`0..86400`) corresponding to `utc_epoch_secs`.
    fn local_second_of_day(&self, utc_epoch_secs: u64) -> u32 {
        let shifted = i128::from(utc_epoch_secs) + i128::from(self.utc_offset_minutes) * 60;
        let rem = shifted.rem_euclid(86_400);
        // `rem` is strictly in `0..86_400`, which always fits in `u32`.
        u32::try_from(rem).unwrap_or(0)
    }

    /// Returns `true` if `utc_epoch_secs` falls within this quiet-hours window in local time.
    pub fn is_quiet_at(&self, utc_epoch_secs: u64) -> bool {
        if !self.is_valid() {
            return false;
        }
        let local_min = u16::try_from(self.local_second_of_day(utc_epoch_secs) / 60).unwrap_or(0);
        if self.start_minute < self.end_minute {
            local_min >= self.start_minute && local_min < self.end_minute
        } else {
            local_min >= self.start_minute || local_min < self.end_minute
        }
    }

    /// When `utc_epoch_secs` is inside quiet hours, returns the exact future UTC epoch second
    /// when the quiet window ends; returns `None` if not currently in quiet hours.
    pub fn next_quiet_end_epoch(&self, utc_epoch_secs: u64) -> Option<u64> {
        if !self.is_quiet_at(utc_epoch_secs) {
            return None;
        }
        let local_sec = u64::from(self.local_second_of_day(utc_epoch_secs));
        let end_sec = u64::from(self.end_minute) * 60;
        let delta = if end_sec > local_sec {
            end_sec - local_sec
        } else {
            86_400 - local_sec + end_sec
        };
        Some(utc_epoch_secs.saturating_add(delta))
    }
}

/// Delivery policy governing hourly rate caps and quiet-hours deferral.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct OutboundPolicy {
    /// Hard maximum deliveries permitted per rolling hour (`Some(0)` denies all deliveries).
    pub max_per_hour: Option<u32>,
    /// Optional local-time quiet hours during which non-urgent deliveries are deferred.
    pub quiet_hours: Option<QuietHours>,
    /// When `true`, urgent deliveries bypass `quiet_hours` (but still obey `max_per_hour`).
    pub allow_urgent_override: bool,
}

/// Result of evaluating an outbound delivery against [`OutboundPolicy`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryVerdict {
    Deliver,
    DeferUntil { resume_epoch_secs: u64 },
    RateLimited,
}

/// Evaluates whether an outbound delivery should proceed immediately, defer until quiet hours
/// end, or be rate-limited.
pub fn evaluate_delivery(
    policy: &OutboundPolicy,
    utc_epoch_secs: u64,
    recent_hour_count: u32,
    is_urgent: bool,
) -> DeliveryVerdict {
    if let Some(limit) = policy.max_per_hour {
        if recent_hour_count >= limit {
            return DeliveryVerdict::RateLimited;
        }
    }
    if !(is_urgent && policy.allow_urgent_override) {
        if let Some(qh) = policy.quiet_hours {
            if let Some(resume_epoch_secs) = qh.next_quiet_end_epoch(utc_epoch_secs) {
                return DeliveryVerdict::DeferUntil { resume_epoch_secs };
            }
        }
    }
    DeliveryVerdict::Deliver
}

/// Canonical durable lifecycle state of an outbound crossing record.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CrossingState {
    Pending,
    Dispatched,
    Delivered,
    Failed,
    DeadLettered,
    Revoked,
}

impl CrossingState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Dispatched => "dispatched",
            Self::Delivered => "delivered",
            Self::Failed => "failed",
            Self::DeadLettered => "dead_lettered",
            Self::Revoked => "revoked",
        }
    }

    pub fn from_str_name(s: &str) -> Option<Self> {
        match s {
            "pending" => Some(Self::Pending),
            "dispatched" => Some(Self::Dispatched),
            "delivered" => Some(Self::Delivered),
            "failed" => Some(Self::Failed),
            "dead_lettered" => Some(Self::DeadLettered),
            "revoked" => Some(Self::Revoked),
            _ => None,
        }
    }

    /// Returns `true` for terminal states with zero legal outgoing transitions.
    pub const fn is_terminal(self) -> bool {
        matches!(self, Self::Delivered | Self::DeadLettered | Self::Revoked)
    }
}

/// Complete, exhaustive table of legal [`CrossingState`] transitions.
///
/// Terminal states (`Delivered`, `DeadLettered`, `Revoked`) have zero outgoing edges.
pub const LEGAL_CROSSING_EDGES: &[(CrossingState, CrossingState)] = &[
    (CrossingState::Pending, CrossingState::Dispatched),
    (CrossingState::Pending, CrossingState::Failed),
    (CrossingState::Pending, CrossingState::Revoked),
    (CrossingState::Dispatched, CrossingState::Delivered),
    (CrossingState::Dispatched, CrossingState::Failed),
    (CrossingState::Dispatched, CrossingState::Revoked),
    (CrossingState::Failed, CrossingState::Pending),
    (CrossingState::Failed, CrossingState::DeadLettered),
    (CrossingState::Failed, CrossingState::Revoked),
];

/// Returns `true` iff transitioning from `from` to `to` is a legal crossing state edge.
pub fn is_legal_crossing_transition(from: CrossingState, to: CrossingState) -> bool {
    LEGAL_CROSSING_EDGES
        .iter()
        .any(|&(src, dst)| src == from && dst == to)
}

/// Generates deterministic SQLite seed statements replacing the contents of a
/// `(from_state, to_state)` legal-edges lookup table so tightening the state machine never leaves
/// stale allowed transitions behind. Rejects invalid SQL identifiers (`^[A-Za-z_][A-Za-z0-9_]*$`).
pub fn crossing_legal_edges_sql_seed(table_name: &str) -> Result<String, &'static str> {
    let bytes = table_name.as_bytes();
    let Some(&first) = bytes.first() else {
        return Err("table_name must not be empty");
    };
    if !(first.is_ascii_alphabetic() || first == b'_')
        || !bytes
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return Err("table_name must match ^[A-Za-z_][A-Za-z0-9_]*$");
    }
    let mut sql = String::new();
    sql.push_str("DELETE FROM ");
    sql.push_str(table_name);
    sql.push_str(";\n");
    for &(from, to) in LEGAL_CROSSING_EDGES {
        sql.push_str("INSERT INTO ");
        sql.push_str(table_name);
        sql.push_str(" (from_state, to_state) VALUES ('");
        sql.push_str(from.as_str());
        sql.push_str("', '");
        sql.push_str(to.as_str());
        sql.push_str("');\n");
    }
    Ok(sql)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authorize_action_is_fail_closed_and_enforces_commit_gates() {
        // Empty allowlist denies everything.
        assert_eq!(
            authorize_action(ActionClass::Read, &[], None, true),
            Err(OutboundDenial::ClassNotAllowed {
                requested: ActionClass::Read
            })
        );
        // Read/Prep succeed without commit gate when allowed.
        assert!(authorize_action(ActionClass::Read, &[ActionClass::Read], None, false).is_ok());
        assert!(authorize_action(ActionClass::Prep, &[ActionClass::Prep], None, false).is_ok());

        // Commit requires gate.
        assert_eq!(
            authorize_action(ActionClass::Commit, &[ActionClass::Commit], None, true),
            Err(OutboundDenial::CommitGateMissing)
        );
        // HandsOn ALWAYS refuses autonomous commit, even with verified approval.
        assert_eq!(
            authorize_action(
                ActionClass::Commit,
                &[ActionClass::Commit],
                Some(CommitGate::HandsOn),
                true,
            ),
            Err(OutboundDenial::HandsOnRequired)
        );
        // Approve requires verified approval.
        assert_eq!(
            authorize_action(
                ActionClass::Commit,
                &[ActionClass::Commit],
                Some(CommitGate::Approve),
                false,
            ),
            Err(OutboundDenial::ApprovalRequired)
        );
        assert!(authorize_action(
            ActionClass::Commit,
            &[ActionClass::Commit],
            Some(CommitGate::Approve),
            true,
        )
        .is_ok());
    }

    #[test]
    fn quiet_hours_handles_overnight_windows_and_negative_positive_utc_offsets() {
        // 22:00 (1320) to 07:00 (420) in UTC-8 (-480 minutes).
        let qh = QuietHours::new(22 * 60, 7 * 60, -8 * 60)
            .unwrap_or_else(|| panic!("valid quiet hours"));

        // 2026-01-01 06:30:00 UTC => 2025-12-31 22:30:00 UTC-8 (inside quiet hours!)
        // End is 2026-01-01 07:00:00 UTC-8 => 2026-01-01 15:00:00 UTC (+8.5h = +30600s).
        let utc_2230_pst: u64 = 1_767_249_000; // 2026-01-01T06:30:00Z
        assert!(qh.is_quiet_at(utc_2230_pst));
        assert_eq!(qh.next_quiet_end_epoch(utc_2230_pst), Some(utc_2230_pst + 30_600));

        // 2026-01-01 15:00:00 UTC => 07:00:00 UTC-8 (exact end -> NOT quiet).
        assert!(!qh.is_quiet_at(utc_2230_pst + 30_600));
        assert_eq!(qh.next_quiet_end_epoch(utc_2230_pst + 30_600), None);

        // Positive offset UTC+9 (+540): daytime quiet 12:00..13:00.
        let lunch_jst = QuietHours::new(12 * 60, 13 * 60, 9 * 60)
            .unwrap_or_else(|| panic!("valid jst quiet hours"));
        // 03:15:30 UTC => 12:15:30 JST (44m30s = 2670s left).
        let utc_031530 = 3 * 3600 + 15 * 60 + 30;
        assert!(lunch_jst.is_quiet_at(utc_031530));
        assert_eq!(lunch_jst.next_quiet_end_epoch(utc_031530), Some(utc_031530 + 2670));
    }

    #[test]
    fn evaluate_delivery_applies_rate_cap_and_urgent_quiet_override() {
        let qh = QuietHours::new(22 * 60, 7 * 60, 0).unwrap_or_else(|| panic!("valid qh"));
        let policy = OutboundPolicy {
            max_per_hour: Some(5),
            quiet_hours: Some(qh),
            allow_urgent_override: true,
        };
        let quiet_ts = 23 * 3600; // 23:00 UTC
        assert_eq!(
            evaluate_delivery(&policy, quiet_ts, 0, false),
            DeliveryVerdict::DeferUntil {
                resume_epoch_secs: quiet_ts + 8 * 3600
            }
        );
        // Urgent overrides quiet hours...
        assert_eq!(
            evaluate_delivery(&policy, quiet_ts, 0, true),
            DeliveryVerdict::Deliver
        );
        // ...but NEVER overrides hard max_per_hour cap!
        assert_eq!(
            evaluate_delivery(&policy, quiet_ts, 5, true),
            DeliveryVerdict::RateLimited
        );
    }

    #[test]
    fn crossing_state_machine_enforces_terminal_states_and_sql_seed() {
        assert!(is_legal_crossing_transition(
            CrossingState::Pending,
            CrossingState::Dispatched
        ));
        assert!(is_legal_crossing_transition(
            CrossingState::Dispatched,
            CrossingState::Delivered
        ));
        assert!(is_legal_crossing_transition(
            CrossingState::Failed,
            CrossingState::Pending
        ));

        let all = [
            CrossingState::Pending,
            CrossingState::Dispatched,
            CrossingState::Delivered,
            CrossingState::Failed,
            CrossingState::DeadLettered,
            CrossingState::Revoked,
        ];
        for terminal in [
            CrossingState::Delivered,
            CrossingState::DeadLettered,
            CrossingState::Revoked,
        ] {
            assert!(terminal.is_terminal());
            for dst in all {
                assert!(
                    !is_legal_crossing_transition(terminal, dst),
                    "terminal {terminal:?} must not transition to {dst:?}"
                );
            }
        }
        assert!(!is_legal_crossing_transition(
            CrossingState::Pending,
            CrossingState::Delivered
        ));

        let sql = crossing_legal_edges_sql_seed("outbox_edges")
            .unwrap_or_else(|e| panic!("valid table name: {e}"));
        assert!(sql.starts_with("DELETE FROM outbox_edges;\n"));
        assert!(sql.contains(
            "INSERT INTO outbox_edges (from_state, to_state) VALUES ('pending', 'dispatched');"
        ));
        assert_eq!(sql.lines().count(), LEGAL_CROSSING_EDGES.len() + 1);
        assert!(crossing_legal_edges_sql_seed("1bad").is_err());
        assert!(crossing_legal_edges_sql_seed("a; DROP TABLE x").is_err());
    }

    #[test]
    fn quiet_hours_try_from_rejects_invalid_windows() {
        assert!(QuietHours::try_from(RawQuietHours {
            start_minute: 600,
            end_minute: 600,
            utc_offset_minutes: 0,
        })
        .is_err());
        assert!(QuietHours::try_from(RawQuietHours {
            start_minute: 1440,
            end_minute: 60,
            utc_offset_minutes: 0,
        })
        .is_err());
        assert!(QuietHours::try_from(RawQuietHours {
            start_minute: 1320,
            end_minute: 420,
            utc_offset_minutes: 900,
        })
        .is_err());
        let ok = QuietHours::try_from(RawQuietHours {
            start_minute: 1320,
            end_minute: 420,
            utc_offset_minutes: -480,
        })
        .unwrap_or_else(|e| panic!("valid qh: {e}"));
        assert_eq!(ok.start_minute(), 1320);
        assert_eq!(ok.end_minute(), 420);
        assert_eq!(ok.utc_offset_minutes(), -480);
    }
}
