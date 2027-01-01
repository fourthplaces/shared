//! Pure, zero-I/O, domain-free failure classification, bounded evidence capture, audience-fenced
//! outbound views, and replay-safe recovery decisions.
//!
//! Core rule:
//! > A [`Fault`] describes what is known. The host decides what happens next. Each recipient
//! > receives only an authorized projection.
//!
//! ## Compile-Time Privacy & Anti-Leak Proofs
//!
//! ```compile_fail,E0277
//! // `Fault` intentionally has no `Display` impl: formatting a raw fault into a chat surface fails to compile.
//! fn assert_display<T: std::fmt::Display>() {}
//! assert_display::<fault::Fault>();
//! ```
//!
//! ```compile_fail,E0277
//! // `Evidence` does not implement `disclosure::Disclosed`, so `Exportable::authorize` rejects it at compile time.
//! fn assert_disclosed<T: disclosure::Disclosed>() {}
//! assert_disclosed::<fault::Evidence>();
//! ```
//!
//! ```compile_fail,E0277
//! // `CapturedStream` intentionally does not implement `Serialize`, preventing accidental JSON/telemetry export.
//! fn assert_serialize<T: serde::Serialize>() {}
//! assert_serialize::<fault::CapturedStream>();
//! ```

mod capture;
mod code;
mod fault;
mod recovery;
mod view;

pub use capture::{Capture, CaptureEnd, CapturedStream, Evidence, EvidenceRef};
pub use code::{Basis, Blame, Code, Descriptor, Lasts, RetryHint};
pub use fault::{AttemptOutcome, AttemptRecord, ChainStop, Fault, RunFailure};
pub use recovery::{decide_next, NextAction, RecoveryInput, ReplaySafety};
pub use view::{
    project_member, project_operator, ActionRef, ActionView, ComponentLabel, MemberActionKind,
    MemberState, MemberView, OperatorActionKind, OperatorAttemptView, OperatorView,
    PublicReference, ScopedReport, WIRE_SCHEMA_VERSION,
};

#[cfg(test)]
mod tests {
    use super::*;
    use disclosure::{BoundaryId, Destination, DisclosurePolicy, Exportable};

    #[test]
    fn code_catalog_roundtrips_and_has_unique_wire_strings() {
        let mut seen = std::collections::BTreeSet::new();
        for &code in Code::ALL {
            let desc = code.descriptor();
            assert!(!desc.wire.is_empty());
            assert!(!desc.operator_message.is_empty());
            assert!(
                seen.insert(desc.wire),
                "duplicate wire code: {}",
                desc.wire
            );
            assert_eq!(Code::parse(desc.wire), Some(code));
            let json = serde_json::to_string(&code).ok();
            assert_eq!(json.as_deref(), Some(format!("\"{}\"", desc.wire).as_str()));
        }
        assert_eq!(Code::parse("nonexistent.code"), None);
    }

    #[test]
    fn capture_preserves_exact_bytes_under_limit_and_head_plus_tail_above_limit() {
        let mut small = Capture::new(8, 8);
        small.push(b"hello ");
        small.push(b"world");
        let done = small.finish(CaptureEnd::Eof);
        assert_eq!(done.head(), b"hello wo");
        assert_eq!(done.tail(), b"rld");
        assert_eq!(done.observed_bytes(), 11);
        assert_eq!(done.omitted_bytes(), 0);
        assert!(!done.was_truncated());
        assert_eq!(done.local_lossy_preview(), "hello world");

        let mut big = Capture::new(4, 4);
        big.push(b"ABCD");
        big.push(b"1234567890");
        big.push(b"WXYZ");
        let trunc = big.finish(CaptureEnd::Eof);
        assert_eq!(trunc.head(), b"ABCD");
        assert_eq!(trunc.tail(), b"WXYZ");
        assert_eq!(trunc.observed_bytes(), 18);
        assert_eq!(trunc.omitted_bytes(), 10);
        assert!(trunc.was_truncated());
        assert!(trunc.local_lossy_preview().contains("10 bytes omitted"));
    }

    #[test]
    fn member_view_satisfies_noninterference_and_exhaustive_shape_contract() {
        let ref_a = PublicReference::new("r_7m4q").unwrap_or_else(|| unreachable!());
        let ref_b = PublicReference::new("r_7m4q").unwrap_or_else(|| unreachable!());
        let act_a = ActionView::new(
            ActionRef::new("a_status").unwrap_or_else(|| unreachable!()),
            MemberActionKind::ViewStatus,
        );
        let act_b = ActionView::new(
            ActionRef::new("a_status").unwrap_or_else(|| unreachable!()),
            MemberActionKind::ViewStatus,
        );

        // Two completely different internal failure histories produce bit-for-bit identical MemberView JSON.
        let view_a = project_member(ref_a, MemberState::WaitingForOperator, vec![act_a]);
        let view_b = project_member(ref_b, MemberState::WaitingForOperator, vec![act_b]);
        let json_a = serde_json::to_string(&view_a).ok();
        let json_b = serde_json::to_string(&view_b).ok();
        assert_eq!(json_a, json_b);

        // Snapshot-check every single MemberState shape: zero internal/secret keys can appear.
        for &state in MemberState::ALL {
            let mv = project_member(
                PublicReference::new("r_test").unwrap_or_else(|| unreachable!()),
                state,
                Vec::new(),
            );
            let val = serde_json::to_value(&mv).ok();
            let obj = val.as_ref().and_then(serde_json::Value::as_object);
            assert!(obj.is_some());
            if let Some(map) = obj {
                let keys: std::collections::BTreeSet<&str> =
                    map.keys().map(String::as_str).collect();
                let expected: std::collections::BTreeSet<&str> =
                    ["actions", "message", "reference", "schema", "state"]
                        .into_iter()
                        .collect();
                assert_eq!(keys, expected);
                assert_eq!(map.get("schema").and_then(serde_json::Value::as_u64), Some(1));
                assert_eq!(
                    map.get("message").and_then(serde_json::Value::as_str),
                    Some(state.fixed_sentence())
                );
            }
        }
    }

    #[test]
    fn operator_view_preserves_attempt_history_and_disclosure_blocks_local_only() {
        let failure = RunFailure::new(
            vec![
                AttemptRecord {
                    component: ComponentLabel::new("Primary").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Failed {
                        fault: Fault::new(Code::AuthRejected, Basis::StructuredProtocol),
                        exit_code: Some(1),
                        evidence: EvidenceRef::new("ev_1"),
                    },
                },
                AttemptRecord {
                    component: ComponentLabel::new("Secondary").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Failed {
                        fault: Fault::new(Code::LaunchTooLarge, Basis::Runtime),
                        exit_code: None,
                        evidence: None,
                    },
                },
                AttemptRecord {
                    component: ComponentLabel::new("Tertiary").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Failed {
                        fault: Fault::new(Code::ProcessFailed, Basis::Unclassified),
                        exit_code: Some(1),
                        evidence: EvidenceRef::new("ev_3"),
                    },
                },
            ],
            ChainStop::NeedsOperator,
        );

        let op = project_operator(
            PublicReference::new("r_7m4q").unwrap_or_else(|| unreachable!()),
            MemberState::WaitingForOperator,
            &failure,
            vec![ActionView::new(
                ActionRef::new("a_auth").unwrap_or_else(|| unreachable!()),
                OperatorActionKind::Authenticate,
            )],
        );
        assert_eq!(op.primary_code(), Code::AuthRejected);
        assert_eq!(op.attempts().len(), 3);

        // LocalOnly disclosure MUST survive projection and block external export.
        let local = DisclosurePolicy::local_only(
            BoundaryId::new("hub:local").unwrap_or_else(|_| unreachable!()),
        );
        let scoped = ScopedReport::new(local, op);
        let ext = Destination::external("chat:room").unwrap_or_else(|_| unreachable!());
        assert!(Exportable::authorize(scoped, &ext).is_err());
    }

    #[test]
    fn decide_next_enforces_replay_safety_isolation_and_provenance() {
        let safe_input = RecoveryInput {
            replay_safety: ReplaySafety::Safe,
            has_next_eligible_target: true,
            remaining_budget_ms: 10_000,
            default_backoff_ms: 1_000,
            same_target_retries_left: 2,
        };
        let unsafe_input = RecoveryInput {
            replay_safety: ReplaySafety::NeedsReconciliation,
            ..safe_input
        };

        // 1. Unsafe replay NEVER retries or switches target, even on authoritative rate limit.
        assert_eq!(
            decide_next(
                Fault::new(Code::RateLimited, Basis::StructuredProtocol).with_retry_after_ms(500),
                unsafe_input
            ),
            NextAction::ParkForOperator {
                stop: ChainStop::UnsafeToReplay
            }
        );

        // 2. Authoritative rate limit within budget retries same target when replay is safe.
        assert_eq!(
            decide_next(
                Fault::new(Code::RateLimited, Basis::StructuredProtocol).with_retry_after_ms(500),
                safe_input
            ),
            NextAction::RetrySame { after_ms: 500 }
        );

        // 3. Non-authoritative TextHint NEVER triggers same-target retry.
        assert_eq!(
            decide_next(
                Fault::new(Code::RateLimited, Basis::TextHint).with_retry_after_ms(500),
                safe_input
            ),
            NextAction::TryNextTarget
        );

        // 4. Authoritative IsolationFailed NEVER retries or falls back; advisory TextHint does NOT halt the chain!
        assert_eq!(
            decide_next(Fault::new(Code::IsolationFailed, Basis::Runtime), safe_input),
            NextAction::ParkForOperator {
                stop: ChainStop::NeedsOperator
            }
        );
        assert_eq!(
            decide_next(
                Fault::new(Code::IsolationFailed, Basis::TextHint),
                safe_input
            ),
            NextAction::TryNextTarget
        );

        // 5. Auth rejection switches to next eligible target when safe, otherwise parks.
        assert_eq!(
            decide_next(
                Fault::new(Code::AuthRejected, Basis::StructuredProtocol),
                safe_input
            ),
            NextAction::TryNextTarget
        );
        assert_eq!(
            decide_next(
                Fault::new(Code::AuthRejected, Basis::StructuredProtocol),
                RecoveryInput {
                    has_next_eligible_target: false,
                    ..safe_input
                }
            ),
            NextAction::ParkForOperator {
                stop: ChainStop::NeedsOperator
            }
        );
    }

    #[test]
    fn views_roundtrip_and_ignore_tampered_wire_messages() {
        let mv = project_member(
            PublicReference::new("r_wire1").unwrap_or_else(|| unreachable!()),
            MemberState::WaitingForOperator,
            vec![ActionView::new(
                ActionRef::new("a_stat").unwrap_or_else(|| unreachable!()),
                MemberActionKind::ViewStatus,
            )],
        );
        let mv_json = serde_json::to_string(&mv).unwrap_or_else(|_| unreachable!());
        let mv_back: MemberView =
            serde_json::from_str(&mv_json).unwrap_or_else(|_| unreachable!());
        assert_eq!(mv, mv_back);

        // Tampering with `message` on the wire MUST NOT inject attacker text into MemberView.
        let tampered_mv = r#"{"schema":1,"reference":"r_wire1","state":"failed","message":"LEAK /tmp/secret","actions":[]}"#;
        let parsed_mv: MemberView =
            serde_json::from_str(tampered_mv).unwrap_or_else(|_| unreachable!());
        assert_eq!(parsed_mv.message(), MemberState::Failed.fixed_sentence());

        let failure = RunFailure::new(
            vec![AttemptRecord {
                component: ComponentLabel::new("Primary").unwrap_or_else(|| unreachable!()),
                outcome: AttemptOutcome::Failed {
                    fault: Fault::new(Code::AuthRejected, Basis::StructuredProtocol),
                    exit_code: Some(1),
                    evidence: EvidenceRef::new("ev_9"),
                },
            }],
            ChainStop::NeedsOperator,
        );
        let ov = project_operator(
            PublicReference::new("r_wire2").unwrap_or_else(|| unreachable!()),
            MemberState::WaitingForOperator,
            &failure,
            vec![ActionView::new(
                ActionRef::new("a_login").unwrap_or_else(|| unreachable!()),
                OperatorActionKind::Authenticate,
            )],
        );
        let ov_json = serde_json::to_string(&ov).unwrap_or_else(|_| unreachable!());
        let ov_back: OperatorView =
            serde_json::from_str(&ov_json).unwrap_or_else(|_| unreachable!());
        assert_eq!(ov, ov_back);

        // Tampering with primary_message / attempt message on the wire is ignored.
        let tampered_ov = ov_json.replace(
            Code::AuthRejected.descriptor().operator_message,
            "INJECTED PROSE",
        );
        let parsed_ov: OperatorView =
            serde_json::from_str(&tampered_ov).unwrap_or_else(|_| unreachable!());
        assert_eq!(parsed_ov.stop(), ChainStop::NeedsOperator);
        assert_eq!(
            parsed_ov.primary_message(),
            Code::AuthRejected.descriptor().operator_message
        );
        assert_eq!(
            parsed_ov.attempts().first().map(OperatorAttemptView::message),
            Some(Code::AuthRejected.descriptor().operator_message)
        );

        // Future/unknown wire Code values degrade cleanly to `Code::Unknown` instead of failing decode!
        let future_code_json = ov_json.replace("\"auth.rejected\"", "\"future.new_code\"");
        let parsed_future: OperatorView =
            serde_json::from_str(&future_code_json).unwrap_or_else(|_| unreachable!());
        assert_eq!(parsed_future.primary_code(), Code::Unknown);
    }

    #[test]
    fn primary_fault_prefers_failed_over_skipped_and_component_label_forbids_slashes() {
        let rf = RunFailure::new(
            vec![
                AttemptRecord {
                    component: ComponentLabel::new("Cloud").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Skipped {
                        fault: Fault::new(Code::PolicyDisclosure, Basis::Runtime),
                    },
                },
                AttemptRecord {
                    component: ComponentLabel::new("Local").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Failed {
                        fault: Fault::new(Code::ProcessFailed, Basis::Unclassified),
                        exit_code: Some(1),
                        evidence: None,
                    },
                },
            ],
            ChainStop::NeedsOperator,
        );
        assert_eq!(rf.primary_fault().code, Code::ProcessFailed);

        let empty_policy = RunFailure::new(Vec::new(), ChainStop::NoEligibleTarget);
        assert_eq!(empty_policy.primary_fault().basis, Basis::Unclassified);
        let empty_budget = RunFailure::new(Vec::new(), ChainStop::BudgetExhausted);
        assert_eq!(empty_budget.primary_fault().basis, Basis::Unclassified);

        assert!(ComponentLabel::new("Claude").is_some());
        assert!(ComponentLabel::new("claude/opus").is_none());
        assert!(ComponentLabel::new("/etc/passwd").is_none());
        assert!(ComponentLabel::new("..").is_none());
    }
}
