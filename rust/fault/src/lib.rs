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
//! // `Fault` intentionally has no `Display` impl: formatting a raw fault into a user surface fails to compile.
//! fn assert_display<T: std::fmt::Display>() {}
//! assert_display::<fault::Fault>();
//! ```
//!
//! ```compile_fail,E0277
//! // `Evidence` intentionally does not implement `Serialize`, preventing accidental JSON/telemetry export.
//! fn assert_serialize<T: serde::Serialize>() {}
//! assert_serialize::<fault::Evidence>();
//! ```
//!
//! ```compile_fail,E0277
//! // `EvidencePayload` intentionally does not implement `Serialize`, preventing raw payload export.
//! fn assert_serialize<T: serde::Serialize>() {}
//! assert_serialize::<fault::EvidencePayload>();
//! ```
//!
//! ```compile_fail,E0277
//! // `CapturedStream` intentionally does not implement `Serialize`, preventing accidental JSON/telemetry export.
//! fn assert_serialize<T: serde::Serialize>() {}
//! assert_serialize::<fault::CapturedStream>();
//! ```
#![cfg_attr(
    feature = "disclosure",
    doc = r#"
```compile_fail,E0277
// `Evidence` does not implement `disclosure::Disclosed`, so `Exportable::authorize` rejects it at compile time.
fn assert_disclosed<T: disclosure::Disclosed>() {}
assert_disclosed::<fault::Evidence>();
```
"#
)]

mod capture;
mod classify;
mod code;
mod fault;
mod recovery;
mod view;

pub use capture::{Capture, CaptureEnd, CapturedStream, Evidence, EvidencePayload, EvidenceRef};
pub use classify::{classify_http_status, classify_spawn_error, parse_retry_after_ms};
pub use code::{Basis, Blame, Code, Descriptor, Lasts, RetryHint};
pub use fault::{AttemptOutcome, AttemptRecord, ChainStop, Fault, RunFailure, StatusDetail};
pub use recovery::{decide_next, NextAction, RecoveryInput, RecoveryPolicy, ReplaySafety};
#[cfg(feature = "disclosure")]
pub use view::ScopedReport;
pub use view::{
    project_member, project_operator, ActionRef, ActionView, ComponentLabel, MemberActionKind,
    MemberState, MemberView, OperatorActionKind, OperatorAttemptView, OperatorView,
    PublicReference, WIRE_SCHEMA_VERSION,
};

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(feature = "disclosure")]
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
        // Per-resource authorization denials must not trip a dependency-wide breaker by default.
        assert_eq!(Code::AccessDenied.descriptor().lasts, Lasts::Attempt);
    }

    #[test]
    fn capture_preserves_exact_bytes_and_evidence_supports_process_response_and_stream() {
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

        let proc_ev = Evidence::process(
            EvidenceRef::new("ev_proc").unwrap_or_else(|| unreachable!()),
            done.clone(),
            trunc.clone(),
            Some(1),
            None,
            None,
        );
        assert!(matches!(
            proc_ev.payload(),
            EvidencePayload::Process {
                exit_code: Some(1),
                ..
            }
        ));

        let resp_ev = Evidence::response(
            EvidenceRef::new("ev_http").unwrap_or_else(|| unreachable!()),
            Some(502),
            done.clone(),
            Some("bad_gateway"),
        );
        assert!(matches!(
            resp_ev.payload(),
            EvidencePayload::Response {
                status_code: Some(502),
                ..
            }
        ));
        assert_eq!(resp_ev.hint_id(), Some("bad_gateway"));

        let stream_ev = Evidence::stream(
            EvidenceRef::new("ev_stream").unwrap_or_else(|| unreachable!()),
            trunc,
            None,
        );
        assert!(matches!(
            stream_ev.payload(),
            EvidencePayload::Stream { .. }
        ));
    }

    #[test]
    fn member_view_satisfies_noninterference_and_persona_free_contract() {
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

        let view_a = project_member(ref_a, MemberState::WaitingForOperator, vec![act_a]);
        let view_b = project_member(ref_b, MemberState::WaitingForOperator, vec![act_b]);
        assert_eq!(serde_json::to_string(&view_a).ok(), serde_json::to_string(&view_b).ok());

        for &state in MemberState::ALL {
            let sentence = state.fixed_sentence();
            assert!(!sentence.starts_with("I "), "member copy must be persona-free: {sentence}");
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
                    Some(sentence)
                );
            }
        }
    }

    #[cfg(feature = "disclosure")]
    #[test]
    fn operator_view_preserves_attempt_history_and_disclosure_blocks_local_only() {
        let failure = RunFailure::new(
            vec![
                AttemptRecord {
                    component: ComponentLabel::new("Primary").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Failed {
                        fault: Fault::new(Code::AuthRejected, Basis::StructuredProtocol),
                        status: Some(StatusDetail::HttpStatus(401)),
                        evidence: EvidenceRef::new("ev_1"),
                    },
                },
                AttemptRecord {
                    component: ComponentLabel::new("Secondary").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Failed {
                        fault: Fault::new(Code::LaunchTooLarge, Basis::Runtime),
                        status: Some(StatusDetail::OsError(7)),
                        evidence: None,
                    },
                },
                AttemptRecord {
                    component: ComponentLabel::new("Tertiary").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Failed {
                        fault: Fault::new(Code::ProcessFailed, Basis::Unclassified),
                        status: Some(StatusDetail::ExitCode(1)),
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
        assert_eq!(
            op.attempts().first().and_then(OperatorAttemptView::status),
            Some(StatusDetail::HttpStatus(401))
        );

        let local = DisclosurePolicy::local_only(
            BoundaryId::new("hub:local").unwrap_or_else(|_| unreachable!()),
        );
        let scoped = ScopedReport::new(local, op);
        let ext = Destination::external("chat:room").unwrap_or_else(|_| unreachable!());
        assert!(Exportable::authorize(scoped, &ext).is_err());
    }

    #[test]
    fn decide_next_enforces_invariants_and_honors_explicit_recovery_policy() {
        let safe_input = RecoveryInput {
            replay_safety: ReplaySafety::Safe,
            has_next_eligible_target: true,
            remaining_budget_ms: 10_000,
            default_backoff_ms: 1_000,
            same_target_retries_left: 2,
            policy: RecoveryPolicy::fail_closed(),
        };
        let unsafe_input = RecoveryInput {
            replay_safety: ReplaySafety::NeedsReconciliation,
            ..safe_input
        };

        // 1. Unsafe replay NEVER retries or switches target, even on authoritative rate limit or isolation failure.
        assert_eq!(
            decide_next(
                Fault::new(Code::RateLimited, Basis::StructuredProtocol).with_retry_after_ms(500),
                unsafe_input
            ),
            NextAction::ParkForOperator {
                stop: ChainStop::UnsafeToReplay
            }
        );
        assert_eq!(
            decide_next(
                Fault::new(Code::IsolationFailed, Basis::Runtime),
                RecoveryInput {
                    policy: RecoveryPolicy {
                        fallback_on_isolation_failure: true,
                        ..RecoveryPolicy::fail_closed()
                    },
                    ..unsafe_input
                }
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

        // 4. Isolation fallback is fail-closed by default, opt-in for multi-node topologies.
        assert_eq!(
            decide_next(Fault::new(Code::IsolationFailed, Basis::Runtime), safe_input),
            NextAction::ParkForOperator {
                stop: ChainStop::NeedsOperator
            }
        );
        assert_eq!(
            decide_next(
                Fault::new(Code::IsolationFailed, Basis::Runtime),
                RecoveryInput {
                    policy: RecoveryPolicy {
                        fallback_on_isolation_failure: true,
                        ..RecoveryPolicy::fail_closed()
                    },
                    ..safe_input
                }
            ),
            NextAction::TryNextTarget
        );

        // 5. Input rejection stops by default, falls back when heterogeneous targets are enabled.
        assert_eq!(
            decide_next(
                Fault::new(Code::InputRejected, Basis::StructuredProtocol),
                safe_input
            ),
            NextAction::Stop {
                stop: ChainStop::NoEligibleTarget
            }
        );
        assert_eq!(
            decide_next(
                Fault::new(Code::InputRejected, Basis::StructuredProtocol),
                RecoveryInput {
                    policy: RecoveryPolicy {
                        fallback_on_input_rejected: true,
                        ..RecoveryPolicy::fail_closed()
                    },
                    ..safe_input
                }
            ),
            NextAction::TryNextTarget
        );

        // 6. Terminal unclassified errors stop in fail-closed mode, park in operator-managed mode.
        let no_more = RecoveryInput {
            has_next_eligible_target: false,
            same_target_retries_left: 0,
            ..safe_input
        };
        assert_eq!(
            decide_next(Fault::new(Code::Unknown, Basis::Unclassified), no_more),
            NextAction::Stop {
                stop: ChainStop::NoEligibleTarget
            }
        );
        assert_eq!(
            decide_next(
                Fault::new(Code::Unknown, Basis::Unclassified),
                RecoveryInput {
                    policy: RecoveryPolicy::operator_managed(),
                    ..no_more
                }
            ),
            NextAction::ParkForOperator {
                stop: ChainStop::NeedsOperator
            }
        );

        // 7. Spending limit vs retry budget vs disclosure policy stay distinct.
        assert_eq!(
            decide_next(
                Fault::new(Code::PaymentRequired, Basis::StructuredProtocol),
                no_more
            ),
            NextAction::ParkForOperator {
                stop: ChainStop::SpendingLimitReached
            }
        );
        assert_eq!(
            decide_next(
                Fault::new(Code::RateLimited, Basis::StructuredProtocol),
                no_more
            ),
            NextAction::Stop {
                stop: ChainStop::RetryBudgetExhausted
            }
        );
        assert_eq!(
            decide_next(
                Fault::new(Code::PolicyDisclosure, Basis::Runtime),
                no_more
            ),
            NextAction::Stop {
                stop: ChainStop::NoEligibleTarget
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

        let tampered_mv = r#"{"schema":1,"reference":"r_wire1","state":"failed","message":"LEAK /tmp/secret","actions":[]}"#;
        let parsed_mv: MemberView =
            serde_json::from_str(tampered_mv).unwrap_or_else(|_| unreachable!());
        assert_eq!(parsed_mv.message(), MemberState::Failed.fixed_sentence());

        let failure = RunFailure::new(
            vec![AttemptRecord {
                component: ComponentLabel::new("Primary").unwrap_or_else(|| unreachable!()),
                outcome: AttemptOutcome::Failed {
                    fault: Fault::new(Code::AuthRejected, Basis::StructuredProtocol),
                    status: Some(StatusDetail::HttpStatus(401)),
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

        let future_code_json = ov_json.replace("\"auth.rejected\"", "\"future.new_code\"");
        let parsed_future: OperatorView =
            serde_json::from_str(&future_code_json).unwrap_or_else(|_| unreachable!());
        assert_eq!(parsed_future.primary_code(), Code::Unknown);
    }

    #[test]
    fn primary_fault_prefers_failed_supports_custom_rank_and_never_fabricates_policy() {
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
                        status: Some(StatusDetail::ExitCode(1)),
                        evidence: None,
                    },
                },
            ],
            ChainStop::NeedsOperator,
        );
        assert_eq!(rf.primary_fault().code, Code::ProcessFailed);

        // Custom ranking lets hosts prioritize skipped policy reasons if desired.
        let policy_first = rf.primary_fault_by(|a| a.outcome.fault().code == Code::PolicyDisclosure);
        assert_eq!(policy_first.code, Code::PolicyDisclosure);

        // Empty `NoEligibleTarget` / `RetryBudgetExhausted` must NOT fabricate `PolicyDisclosure` or `PaymentRequired`.
        let empty_none = RunFailure::new(Vec::new(), ChainStop::NoEligibleTarget);
        assert_eq!(empty_none.primary_fault().code, Code::Unknown);
        let empty_retry = RunFailure::new(Vec::new(), ChainStop::RetryBudgetExhausted);
        assert_eq!(empty_retry.primary_fault().code, Code::Unknown);
        let empty_spend = RunFailure::new(Vec::new(), ChainStop::SpendingLimitReached);
        assert_eq!(empty_spend.primary_fault().code, Code::PaymentRequired);

        assert!(ComponentLabel::new("Primary").is_some());
        assert!(ComponentLabel::new("primary/sub").is_none());
        assert!(ComponentLabel::new("/etc/passwd").is_none());
        assert!(ComponentLabel::new("..").is_none());
    }

    #[test]
    fn standard_spawn_and_http_classifiers_cover_posix_and_rfc9110() {
        let not_found = std::io::Error::new(std::io::ErrorKind::NotFound, "missing bin");
        let (f_nf, _) = classify_spawn_error(&not_found);
        assert_eq!(f_nf, Fault::new(Code::LaunchMissing, Basis::Runtime));

        #[cfg(unix)]
        {
            let e2big = std::io::Error::from_raw_os_error(7);
            let (f_big, st_big) = classify_spawn_error(&e2big);
            assert_eq!(f_big, Fault::new(Code::LaunchTooLarge, Basis::Runtime));
            assert_eq!(st_big, Some(StatusDetail::OsError(7)));
        }

        assert_eq!(parse_retry_after_ms(" 42 "), Some(42_000));
        assert_eq!(parse_retry_after_ms("0"), Some(0));
        assert_eq!(parse_retry_after_ms(""), None);
        assert_eq!(parse_retry_after_ms("-5"), None);
        assert_eq!(parse_retry_after_ms("Wed, 21 Oct 2015 07:28:00 GMT"), None);

        assert_eq!(classify_http_status(200, None), None);
        assert_eq!(classify_http_status(302, None), None);
        assert_eq!(
            classify_http_status(401, None),
            Some(Fault::new(Code::AuthRejected, Basis::StructuredProtocol))
        );
        assert_eq!(
            classify_http_status(402, None),
            Some(Fault::new(Code::PaymentRequired, Basis::StructuredProtocol))
        );
        assert_eq!(
            classify_http_status(403, None),
            Some(Fault::new(Code::AccessDenied, Basis::StructuredProtocol))
        );
        assert_eq!(
            classify_http_status(413, None),
            Some(Fault::new(Code::InputTooLarge, Basis::StructuredProtocol))
        );
        assert_eq!(
            classify_http_status(429, Some(30_000)),
            Some(Fault::new(Code::RateLimited, Basis::StructuredProtocol).with_retry_after_ms(30_000))
        );
        assert_eq!(
            classify_http_status(503, Some(5_000)),
            Some(Fault::new(Code::Unavailable, Basis::StructuredProtocol).with_retry_after_ms(5_000))
        );
        assert_eq!(
            classify_http_status(418, None),
            Some(Fault::new(Code::Unknown, Basis::Unclassified))
        );
    }
}
