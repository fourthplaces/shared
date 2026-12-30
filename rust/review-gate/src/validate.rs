use std::collections::{BTreeMap, BTreeSet};

use crate::digest::{canonical_digest, constant_time_str_eq};
use crate::types::{
    GateResponse, InputField, InputValue, ReviewArtifact, ReviewGate, ReviewGateError,
    SurfacePresentation,
};

/// Classifies the sharpest UX presentation for a [`ReviewGate`] across Slack, TUI, and Web.
pub fn classify_presentation(gate: &ReviewGate) -> SurfacePresentation {
    if gate.hands_on_only {
        return SurfacePresentation::WebReviewPage;
    }
    let has_heavy_artifact = gate.artifacts.iter().any(|a| match a {
        ReviewArtifact::SandboxedHtml { .. } | ReviewArtifact::Media { .. } => true,
        ReviewArtifact::Markdown { body, .. } => body.len() > 800,
        ReviewArtifact::Fields { rows, .. } => rows.len() > 6,
    });
    if has_heavy_artifact {
        return SurfacePresentation::WebReviewPage;
    }
    match gate.inputs.as_slice() {
        [] => SurfacePresentation::InlineConfirm,
        [InputField::Select { options, .. }] if !options.is_empty() && options.len() <= 4 => {
            SurfacePresentation::InlineSingleSelect
        }
        _ => SurfacePresentation::WebReviewPage,
    }
}

/// Validates a [`GateResponse`] against its [`ReviewGate`], enforcing:
/// 1. Exact `gate_id` match.
/// 2. Constant-time `expected_digest == canonical_digest(gate)` match (zero bait-and-switch).
/// 3. When `approved == true`: no unknown field IDs, all required fields populated, valid option
///    IDs, and `MultiSelect` `min`/`max` bounds satisfied.
pub fn validate_response(
    gate: &ReviewGate,
    resp: &GateResponse,
) -> Result<(), ReviewGateError> {
    validate_response_at(gate, resp, resp.decided_at)
}

/// Validates a [`GateResponse`] against its [`ReviewGate`] at caller-supplied epoch `now_secs`,
/// enforcing `expires_at`, exact `gate_id`, constant-time `expected_digest`, `allow_revise`,
/// and field schemas.
pub fn validate_response_at(
    gate: &ReviewGate,
    resp: &GateResponse,
    now_secs: u64,
) -> Result<(), ReviewGateError> {
    if resp.gate_id != gate.id {
        return Err(ReviewGateError::GateIdMismatch {
            expected: gate.id.clone(),
            actual: resp.gate_id.clone(),
        });
    }
    if let Some(exp) = gate.expires_at {
        if now_secs > exp {
            return Err(ReviewGateError::Expired {
                expires_at: exp,
                now: now_secs,
            });
        }
    }
    let actual_digest = canonical_digest(gate);
    if !constant_time_str_eq(&resp.expected_digest, &actual_digest) {
        return Err(ReviewGateError::DigestMismatch);
    }

    let mut schema_by_id: BTreeMap<&str, &InputField> = BTreeMap::new();
    for field in &gate.inputs {
        let fid = field.id();
        if schema_by_id.insert(fid, field).is_some() {
            return Err(ReviewGateError::DuplicateFieldId(fid.to_string()));
        }
    }

    if let Some(ref note) = resp.revise_note {
        if !gate.allow_revise {
            return Err(ReviewGateError::ReviseNotAllowed);
        }
        if note.trim().is_empty() {
            return Err(ReviewGateError::EmptyReviseNote);
        }
        if !resp.approved {
            return Ok(());
        }
    }

    if !resp.approved {
        return Ok(());
    }
    if gate.hands_on_only {
        return Err(ReviewGateError::HandsOnRequired);
    }

    for k in resp.values.keys() {
        if !schema_by_id.contains_key(k.as_str()) {
            return Err(ReviewGateError::UnknownField(k.clone()));
        }
    }

    for field in &gate.inputs {
        let fid = field.id();
        let val = resp.values.get(fid);
        match field {
            InputField::Text { required, .. } | InputField::TextArea { required, .. } => {
                match val {
                    Some(InputValue::Text(s)) => {
                        if *required && s.trim().is_empty() {
                            return Err(ReviewGateError::MissingRequiredField(fid.to_string()));
                        }
                    }
                    Some(_) => {
                        return Err(ReviewGateError::WrongValueType {
                            field: fid.to_string(),
                        });
                    }
                    None if *required => {
                        return Err(ReviewGateError::MissingRequiredField(fid.to_string()));
                    }
                    None => {}
                }
            }
            InputField::Select {
                options, required, ..
            } => {
                let valid_ids: BTreeSet<&str> = options.iter().map(|o| o.id.as_str()).collect();
                match val {
                    Some(InputValue::Text(choice)) => {
                        if choice.trim().is_empty() {
                            if *required {
                                return Err(ReviewGateError::MissingRequiredField(
                                    fid.to_string(),
                                ));
                            }
                        } else if !valid_ids.contains(choice.as_str()) {
                            return Err(ReviewGateError::InvalidOption {
                                field: fid.to_string(),
                                option: choice.clone(),
                            });
                        }
                    }
                    Some(_) => {
                        return Err(ReviewGateError::WrongValueType {
                            field: fid.to_string(),
                        });
                    }
                    None if *required => {
                        return Err(ReviewGateError::MissingRequiredField(fid.to_string()));
                    }
                    None => {}
                }
            }
            InputField::MultiSelect {
                options, min, max, ..
            } => {
                let valid_ids: BTreeSet<&str> = options.iter().map(|o| o.id.as_str()).collect();
                let picked: &[String] = match val {
                    Some(InputValue::MultiSelected(items)) => items.as_slice(),
                    Some(_) => {
                        return Err(ReviewGateError::WrongValueType {
                            field: fid.to_string(),
                        });
                    }
                    None => &[],
                };
                for item in picked {
                    if !valid_ids.contains(item.as_str()) {
                        return Err(ReviewGateError::InvalidOption {
                            field: fid.to_string(),
                            option: item.clone(),
                        });
                    }
                }
                if let Some(lo) = min {
                    if picked.len() < *lo {
                        return Err(ReviewGateError::TooFewSelections {
                            field: fid.to_string(),
                            min: *lo,
                            actual: picked.len(),
                        });
                    }
                }
                if let Some(hi) = max {
                    if picked.len() > *hi {
                        return Err(ReviewGateError::TooManySelections {
                            field: fid.to_string(),
                            max: *hi,
                            actual: picked.len(),
                        });
                    }
                }
            }
            InputField::Bool { .. } => {
                if let Some(v) = val {
                    if !matches!(v, InputValue::Bool(_)) {
                        return Err(ReviewGateError::WrongValueType {
                            field: fid.to_string(),
                        });
                    }
                }
            }
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::InputOption;

    fn sample_gate() -> ReviewGate {
        ReviewGate {
            id: "gate-42".into(),
            scope: "housing".into(),
            title: "Submit maintenance request".into(),
            summary: "Kitchen sink P-trap leak".into(),
            artifacts: vec![
                ReviewArtifact::Fields {
                    title: "Locked Destination".into(),
                    rows: vec![
                        ("Portal".into(), "portal.mybuilding.com".into()),
                        ("Unit".into(), "4B".into()),
                    ],
                },
                ReviewArtifact::SandboxedHtml {
                    title: "Preview".into(),
                    html: "<p>Safe preview</p>".into(),
                },
            ],
            inputs: vec![
                InputField::Select {
                    id: "slot".into(),
                    label: "Preferred plumber slot".into(),
                    options: vec![
                        InputOption {
                            id: "thu10".into(),
                            label: "Thu 10am".into(),
                            detail: None,
                        },
                        InputOption {
                            id: "fri14".into(),
                            label: "Fri 2pm".into(),
                            detail: None,
                        },
                    ],
                    default: Some("thu10".into()),
                    required: true,
                },
                InputField::TextArea {
                    id: "notes".into(),
                    label: "Additional notes".into(),
                    default: "Slow drip under sink".into(),
                    required: false,
                    placeholder: None,
                },
            ],
            approve_label: "Submit to Portal".into(),
            cancel_label: "Cancel".into(),
            allow_revise: true,
            hands_on_only: false,
            expires_at: Some(500),
        }
    }

    #[test]
    fn validates_digest_required_fields_and_blocks_tampering() {
        let gate = sample_gate();
        assert_eq!(
            classify_presentation(&gate),
            SurfacePresentation::WebReviewPage
        );
        let digest = canonical_digest(&gate);
        let mut values = BTreeMap::new();
        values.insert("slot".into(), InputValue::Text("thu10".into()));
        values.insert(
            "notes".into(),
            InputValue::Text("Call first — dog in unit".into()),
        );
        let ok_resp = GateResponse {
            gate_id: "gate-42".into(),
            expected_digest: digest.clone(),
            approved: true,
            revise_note: None,
            values: values.clone(),
            responder: "owner".into(),
            decided_at: 100,
        };
        assert!(validate_response(&gate, &ok_resp).is_ok());

        // Expired gate fails closed!
        assert_eq!(
            validate_response_at(&gate, &ok_resp, 501),
            Err(ReviewGateError::Expired {
                expires_at: 500,
                now: 501
            })
        );

        // Revise outcome succeeds without requiring approval form fields!
        let rev_resp = GateResponse {
            gate_id: "gate-42".into(),
            expected_digest: digest.clone(),
            approved: false,
            revise_note: Some("Ask for next week instead".into()),
            values: BTreeMap::new(),
            responder: "owner".into(),
            decided_at: 120,
        };
        assert!(rev_resp.is_revise());
        assert!(validate_response_at(&gate, &rev_resp, 120).is_ok());

        // Bait-and-switch mutation of locked artifact breaks digest!
        let mut mutated = gate.clone();
        if let Some(first) = mutated.artifacts.first_mut() {
            *first = ReviewArtifact::Fields {
                title: "Locked Destination".into(),
                rows: vec![("Portal".into(), "evil.example".into())],
            };
        }
        assert_eq!(
            validate_response(&mutated, &ok_resp),
            Err(ReviewGateError::DigestMismatch)
        );

        // Invalid option id rejected!
        let mut bad_opt = ok_resp.clone();
        bad_opt
            .values
            .insert("slot".into(), InputValue::Text("sat99".into()));
        assert!(matches!(
            validate_response(&gate, &bad_opt),
            Err(ReviewGateError::InvalidOption { .. })
        ));

        // Unknown field rejected!
        let mut extra = ok_resp;
        extra
            .values
            .insert("injected".into(), InputValue::Text("x".into()));
        assert_eq!(
            validate_response(&gate, &extra),
            Err(ReviewGateError::UnknownField("injected".into()))
        );
    }

    #[test]
    fn presentation_collapses_for_confirm_and_inline_single_select() {
        let confirm = ReviewGate {
            id: "g1".into(),
            scope: "amoeba".into(),
            title: "Merge PR".into(),
            summary: "All walls green".into(),
            artifacts: vec![ReviewArtifact::Fields {
                title: "Target".into(),
                rows: vec![("Branch".into(), "main".into())],
            }],
            inputs: vec![],
            approve_label: "Merge".into(),
            cancel_label: "Cancel".into(),
            allow_revise: false,
            hands_on_only: false,
            expires_at: None,
        };
        assert_eq!(
            classify_presentation(&confirm),
            SurfacePresentation::InlineConfirm
        );

        let mut hands_on = confirm.clone();
        hands_on.hands_on_only = true;
        assert_eq!(
            classify_presentation(&hands_on),
            SurfacePresentation::WebReviewPage
        );
        let ho_resp = GateResponse {
            gate_id: hands_on.id.clone(),
            expected_digest: canonical_digest(&hands_on),
            approved: true,
            revise_note: None,
            values: BTreeMap::new(),
            responder: "owner".into(),
            decided_at: 100,
        };
        assert_eq!(
            validate_response_at(&hands_on, &ho_resp, 100),
            Err(ReviewGateError::HandsOnRequired)
        );

        let mut single = confirm;
        single.inputs = vec![InputField::Select {
            id: "slot".into(),
            label: "Pick slot".into(),
            options: vec![
                InputOption {
                    id: "a".into(),
                    label: "Thu 10am".into(),
                    detail: None,
                },
                InputOption {
                    id: "b".into(),
                    label: "Fri 2pm".into(),
                    detail: None,
                },
            ],
            default: None,
            required: true,
        }];
        assert_eq!(
            classify_presentation(&single),
            SurfacePresentation::InlineSingleSelect
        );
    }
}
