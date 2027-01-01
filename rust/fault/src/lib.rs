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

```compile_fail,E0277
// `ScopedReport` intentionally does not implement `Serialize`: callers must authorize via `Exportable::authorize`.
fn assert_serialize<T: serde::Serialize>() {}
assert_serialize::<fault::ScopedReport<fault::OperatorView>>();
```

```compile_fail,E0277
// `ScopedReport` is sealed to `OutboundView` (`MemberView` / `OperatorView`), so `Evidence` cannot be wrapped.
fn wrap_evidence(p: disclosure::DisclosurePolicy, e: fault::Evidence) {
    let _ = fault::ScopedReport::new(p, e);
}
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
pub use fault::{
    AttemptOutcome, AttemptRecord, ChainStop, ComponentLabel, Fault, RunFailure, StatusDetail,
};
pub use recovery::{decide_next, NextAction, RecoveryInput, RecoveryPolicy, ReplaySafety};
#[cfg(feature = "disclosure")]
pub use view::{OutboundView, ScopedReport};
pub use view::{
    project_member, project_operator, project_operator_with_primary, ActionRef, ActionView,
    MemberActionKind, MemberState, MemberView, OperatorActionKind, OperatorAttemptView,
    OperatorView, PublicReference, WIRE_SCHEMA_VERSION,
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
        assert_eq!(Code::AccessDenied.descriptor().lasts, Lasts::Attempt);
    }

    #[test]
    fn capture_preserves_multibyte_utf8_across_head_seam_and_rejects_incomplete_complete_bytes() {
        // Exact multibyte UTF-8 character (`é` = [0xC3, 0xA9]) straddling `head_limit = 4`.
        let mut seam = Capture::new(4, 16);
        let payload = "abcédef".as_bytes();
        seam.push(payload);
        let done = seam.finish(CaptureEnd::Eof);
        assert_eq!(done.omitted_bytes(), 0);
        assert_eq!(done.complete_bytes().as_deref(), Some(payload));
        assert_eq!(done.local_lossy_preview(), "abcédef");

        // Transforming untruncated bytes handles tokens straddling head/tail and preserves counters.
        let scrubbed = done.map_bytes_preserving_meta(|b| {
            String::from_utf8_lossy(b)
                .replace("cé", "[REDACTED]")
                .into_bytes()
        });
        assert_eq!(scrubbed.observed_bytes(), payload.len() as u64);
        assert_eq!(scrubbed.omitted_bytes(), 0);
        assert!(scrubbed.was_transformed());
        assert_eq!(scrubbed.complete_bytes(), None);
        assert_eq!(scrubbed.local_lossy_preview(), "ab[REDACTED]def");

        // Truncated streams or ReadFailed/DrainDeadline MUST return `None` from `complete_bytes()`.
        let mut big = Capture::new(4, 4);
        big.push(b"ABCD1234567890WXYZ");
        let trunc = big.finish(CaptureEnd::Eof);
        assert_eq!(trunc.head(), b"ABCD");
        assert_eq!(trunc.tail(), b"WXYZ");
        assert_eq!(trunc.omitted_bytes(), 10);
        assert_eq!(trunc.complete_bytes(), None);
        assert!(trunc.local_lossy_preview().contains("10 bytes omitted"));

        let mut cutoff = Capture::new(16, 16);
        cutoff.push(b"{}");
        let drain_cut = cutoff.finish(CaptureEnd::DrainDeadline);
        assert_eq!(drain_cut.complete_bytes(), None);

        let mut failed = Capture::new(16, 16);
        failed.push(b"{}");
        let read_err = failed.finish(CaptureEnd::ReadFailed);
        assert_eq!(read_err.complete_bytes(), None);

        // Path traversal / hidden-dot refs MUST be rejected by `EvidenceRef::new`.
        assert!(EvidenceRef::new("ev_1").is_some());
        assert!(EvidenceRef::new(".").is_none());
        assert!(EvidenceRef::new("..").is_none());
        assert!(EvidenceRef::new(".hidden").is_none());
        assert!(EvidenceRef::new("a..b").is_none());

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
            done,
            Some("bad_gateway"),
        );
        assert!(matches!(
            resp_ev.payload(),
            EvidencePayload::Response {
                status_code: Some(502),
                ..
            }
        ));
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
        assert_eq!(
            serde_json::to_string(&view_a).ok(),
            serde_json::to_string(&view_b).ok()
        );

        for &state in MemberState::ALL {
            let sentence = state.fixed_sentence();
            assert!(
                !sentence.starts_with("I "),
                "member copy must be persona-free: {sentence}"
            );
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
                assert_eq!(
                    map.get("schema").and_then(serde_json::Value::as_u64),
                    Some(1)
                );
                assert_eq!(
                    map.get("message").and_then(serde_json::Value::as_str),
                    Some(sentence)
                );
            }
        }
    }

    #[cfg(feature = "disclosure")]
    #[test]
    fn scoped_report_requires_disclosure_authorization_before_extracting_view() {
        let failure = RunFailure::new(
            vec![
                AttemptRecord {
                    component: ComponentLabel::new("Cloud").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Skipped {
                        fault: Fault::new(Code::PolicyDisclosure, Basis::Runtime),
                    },
                },
                AttemptRecord {
                    component: ComponentLabel::new("Primary").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Failed {
                        fault: Fault::new(Code::AuthRejected, Basis::StructuredProtocol),
                        status: Some(StatusDetail::HttpStatus(401)),
                        evidence: EvidenceRef::new("ev_1"),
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
        assert_eq!(op.attempts().len(), 2);
        assert_eq!(op.attempts().first().map(OperatorAttemptView::attempted), Some(false));
        assert_eq!(op.attempts().get(1).map(OperatorAttemptView::attempted), Some(true));

        let origin = BoundaryId::new("hub:local").unwrap_or_else(|_| unreachable!());
        let ext = Destination::external("chat:room").unwrap_or_else(|_| unreachable!());

        let local_scoped = ScopedReport::new(DisclosurePolicy::local_only(origin.clone()), op.clone());
        let debug_text = format!("{local_scoped:?}");
        assert_eq!(debug_text, "ScopedReport(..)");
        assert!(!debug_text.contains("Primary"));
        assert!(!debug_text.contains("r_7m4q"));
        assert!(!debug_text.contains("ev_1"));
        assert!(Exportable::authorize(local_scoped, &ext).is_err());

        let allowed_scoped = ScopedReport::new(
            DisclosurePolicy::allow_destinations(origin, [ext.clone()]),
            op.clone(),
        );
        let exported = Exportable::authorize(allowed_scoped, &ext).unwrap_or_else(|_| unreachable!());
        assert_eq!(ScopedReport::into_authorized(exported), op);
    }

    #[test]
    fn decide_next_enforces_invariants_and_consistent_provenance_gating() {
        let safe_input = RecoveryInput {
            replay_safety: ReplaySafety::Safe,
            has_next_eligible_target: true,
            remaining_backoff_budget_ms: 10_000,
            default_backoff_ms: 1_000,
            same_target_retries_left: 2,
            policy: RecoveryPolicy::fail_closed(),
        };
        let unsafe_input = RecoveryInput {
            replay_safety: ReplaySafety::NeedsReconciliation,
            ..safe_input
        };

        // 1. Unsafe replay NEVER retries or switches target.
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

        // 3. Weaker TextHint evidence NEVER bypasses fail-closed IsolationFailed!
        assert_eq!(
            decide_next(
                Fault::new(Code::IsolationFailed, Basis::TextHint),
                safe_input
            ),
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

        // 4. InputTooLarge & InputRejected do NOT implicitly fail over unless explicitly enabled.
        assert_eq!(
            decide_next(
                Fault::new(Code::InputTooLarge, Basis::StructuredProtocol),
                safe_input
            ),
            NextAction::Stop {
                stop: ChainStop::TargetsExhausted
            }
        );
        assert_eq!(
            decide_next(
                Fault::new(Code::InputTooLarge, Basis::StructuredProtocol),
                RecoveryInput {
                    policy: RecoveryPolicy {
                        fallback_on_input_too_large: true,
                        ..RecoveryPolicy::fail_closed()
                    },
                    ..safe_input
                }
            ),
            NextAction::TryNextTarget
        );

        // 4b. OutputTooLarge stops fail-closed even when `fallback_on_input_too_large` is enabled.
        assert_eq!(
            decide_next(
                Fault::new(Code::OutputTooLarge, Basis::Runtime),
                RecoveryInput {
                    policy: RecoveryPolicy {
                        fallback_on_input_too_large: true,
                        ..RecoveryPolicy::fail_closed()
                    },
                    ..safe_input
                }
            ),
            NextAction::Stop {
                stop: ChainStop::TargetsExhausted
            }
        );

        // 5. TextHint InputRejected does not hijack automation inconsistently.
        assert_eq!(
            decide_next(Fault::new(Code::InputRejected, Basis::TextHint), safe_input),
            NextAction::TryNextTarget
        );

        // 6. TextHint RateLimited with no next target must NOT lie and report RetryBudgetExhausted.
        let no_more = RecoveryInput {
            has_next_eligible_target: false,
            ..safe_input
        };
        assert_eq!(
            decide_next(Fault::new(Code::RateLimited, Basis::TextHint), no_more),
            NextAction::Stop {
                stop: ChainStop::TargetsExhausted
            }
        );
        assert_eq!(
            decide_next(
                Fault::new(Code::RateLimited, Basis::StructuredProtocol),
                RecoveryInput {
                    same_target_retries_left: 0,
                    ..no_more
                }
            ),
            NextAction::Stop {
                stop: ChainStop::RetryBudgetExhausted
            }
        );
    }

    #[test]
    fn views_roundtrip_preserve_attempted_and_ignore_tampered_prose() {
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
            vec![
                AttemptRecord {
                    component: ComponentLabel::new("Skipped").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Skipped {
                        fault: Fault::new(Code::PolicyDisclosure, Basis::Runtime),
                    },
                },
                AttemptRecord {
                    component: ComponentLabel::new("Primary").unwrap_or_else(|| unreachable!()),
                    outcome: AttemptOutcome::Failed {
                        fault: Fault::new(Code::AuthRejected, Basis::StructuredProtocol),
                        status: Some(StatusDetail::HttpStatus(401)),
                        evidence: EvidenceRef::new("ev_9"),
                    },
                },
            ],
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
        assert_eq!(
            parsed_ov.primary_message(),
            Code::AuthRejected.descriptor().operator_message
        );
        assert_eq!(
            parsed_ov.attempts().first().map(OperatorAttemptView::attempted),
            Some(false)
        );
        assert_eq!(
            parsed_ov.attempts().get(1).map(OperatorAttemptView::attempted),
            Some(true)
        );

        let custom_ov = project_operator_with_primary(
            PublicReference::new("r_wire3").unwrap_or_else(|| unreachable!()),
            MemberState::Failed,
            &failure,
            failure.primary_fault_by(|a| a.outcome.fault().code == Code::PolicyDisclosure),
            Vec::new(),
        );
        assert_eq!(custom_ov.primary_code(), Code::PolicyDisclosure);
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
        assert_eq!(parse_retry_after_ms(""), None);

        assert_eq!(classify_http_status(200, None), None);
        assert_eq!(
            classify_http_status(401, None),
            Some(Fault::new(Code::AuthRejected, Basis::StructuredProtocol))
        );
        assert_eq!(
            classify_http_status(429, Some(30_000)),
            Some(Fault::new(Code::RateLimited, Basis::StructuredProtocol).with_retry_after_ms(30_000))
        );
        // 501 / 505 are NOT transient backoff-retryable Unavailable!
        assert_eq!(
            classify_http_status(501, None),
            Some(Fault::new(Code::Unknown, Basis::Unclassified))
        );
        assert_eq!(
            classify_http_status(505, None),
            Some(Fault::new(Code::Unknown, Basis::Unclassified))
        );
        assert_eq!(
            classify_http_status(503, Some(5_000)),
            Some(Fault::new(Code::Unavailable, Basis::StructuredProtocol).with_retry_after_ms(5_000))
        );
    }
}
