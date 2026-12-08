use std::collections::HashSet;

use crate::types::{
    check_non_empty, check_optional_text, truncate_chars, ItemPriority, Keyframe, KeyframeDraft,
    KeyframeError, KeyframeStatus, LockAuthority, LockedInvariant, SignedDecision, StreamItem,
    DETERMINISTIC_MADE_BY, MAX_ACTIVE_INVARIANTS, MAX_FOCUS_CHARS, MAX_INVARIANT_CHARS,
    MAX_LIST_ITEMS,
};

/// Checks whether a stream's latest keyframe matches the caller's expected generator id.
pub fn keyframe_status(kf: Option<&Keyframe>, expected_made_by: &str) -> KeyframeStatus {
    match kf {
        None => KeyframeStatus::Missing,
        Some(existing) if existing.made_by == expected_made_by => KeyframeStatus::Current,
        Some(_) => KeyframeStatus::Stale,
    }
}

/// Adds a validated [`LockedInvariant`] onto `kf`, enforcing uniqueness, length, and active cap.
pub fn lock_invariant(kf: &mut Keyframe, inv: LockedInvariant) -> Result<(), KeyframeError> {
    let id = check_non_empty("invariant.id", inv.id)?;
    let text = check_non_empty("invariant.text", inv.text)?;
    let locked_by = check_non_empty("invariant.locked_by", inv.locked_by)?;
    let source_ref = check_optional_text("invariant.source_ref", inv.source_ref)?;

    let char_len = text.chars().count();
    if char_len > MAX_INVARIANT_CHARS {
        return Err(KeyframeError::InvariantTooLong {
            id,
            actual: char_len,
        });
    }
    if kf.invariants.iter().any(|existing| existing.id == id) {
        return Err(KeyframeError::DuplicateId {
            kind: "invariant",
            id,
        });
    }
    if inv.active && kf.active_invariants().count() >= MAX_ACTIVE_INVARIANTS {
        return Err(KeyframeError::InvariantCapReached {
            stream_id: kf.stream_id.clone(),
        });
    }

    kf.invariants.push(LockedInvariant {
        id,
        text,
        locked_by,
        owner_locked: inv.owner_locked,
        source_ref,
        active: inv.active,
    });
    Ok(())
}

/// Revokes an active [`LockedInvariant`], enforcing monotonic owner locks.
pub fn revoke_invariant(
    kf: &mut Keyframe,
    id: &str,
    auth: LockAuthority<'_>,
) -> Result<(), KeyframeError> {
    let Some(target) = kf.invariants.iter_mut().find(|inv| inv.id == id) else {
        return Err(KeyframeError::InvariantNotFound { id: id.to_string() });
    };

    let allowed = match auth {
        LockAuthority::Owner => true,
        LockAuthority::Scoped {
            actor_id,
            can_revoke_ids,
        } => {
            !target.owner_locked
                && (target.locked_by == actor_id
                    || can_revoke_ids.iter().any(|&allowed_id| allowed_id == target.locked_by))
        }
    };
    if !allowed {
        return Err(KeyframeError::AuthorityDenied { id: id.to_string() });
    }

    target.active = false;
    Ok(())
}

/// Appends a validated [`SignedDecision`] to `kf`, optionally marking an earlier
/// decision superseded in the same atomic step.
pub fn record_decision(
    kf: &mut Keyframe,
    dec: SignedDecision,
    supersedes: Option<&str>,
) -> Result<(), KeyframeError> {
    let id = check_non_empty("decision.id", dec.id)?;
    let topic = check_non_empty("decision.topic", dec.topic)?;
    let choice = check_non_empty("decision.choice", dec.choice)?;
    let rationale = check_non_empty("decision.rationale", dec.rationale)?;
    let created_at = check_non_empty("decision.created_at", dec.created_at)?;
    let source_ref = check_optional_text("decision.source_ref", dec.source_ref)?;
    let superseded_by = check_optional_text("decision.superseded_by", dec.superseded_by)?;

    if kf.decisions.iter().any(|existing| existing.id == id) {
        return Err(KeyframeError::DuplicateId {
            kind: "decision",
            id,
        });
    }

    let mut signed_by = Vec::new();
    for signer in dec.signed_by {
        let cleaned = check_non_empty("decision.signed_by", signer)?;
        if !signed_by.contains(&cleaned) {
            signed_by.push(cleaned);
        }
    }

    if let Some(old_id) = supersedes {
        let Some(old) = kf.decisions.iter().find(|existing| existing.id == old_id) else {
            return Err(KeyframeError::DecisionNotFound {
                id: old_id.to_string(),
            });
        };
        if let Some(existing_by) = &old.superseded_by {
            return Err(KeyframeError::DecisionAlreadySuperseded {
                id: old_id.to_string(),
                by: existing_by.clone(),
            });
        }
    }

    if let Some(old_id) = supersedes {
        if let Some(old) = kf.decisions.iter_mut().find(|existing| existing.id == old_id) {
            old.superseded_by = Some(id.clone());
        }
    }

    kf.decisions.push(SignedDecision {
        id,
        topic,
        choice,
        rationale,
        signed_by,
        source_ref,
        created_at,
        superseded_by,
    });
    Ok(())
}

/// Zero-LLM deterministic fold: constructs a [`KeyframeDraft`] directly from the raw new
/// span since `prev` without any model call.
pub fn fold_deterministic(
    prev: Option<&Keyframe>,
    new_items: &[StreamItem<'_>],
    focus: Option<&str>,
) -> KeyframeDraft {
    let derived_focus = focus
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| truncate_chars(s, MAX_FOCUS_CHARS))
        .or_else(|| {
            new_items
                .iter()
                .rev()
                .find(|item| item.priority == ItemPriority::High && !item.text.trim().is_empty())
                .map(|item| truncate_chars(item.text.trim(), MAX_FOCUS_CHARS))
        })
        .or_else(|| prev.map(|p| p.focus.clone()))
        .unwrap_or_default();

    KeyframeDraft {
        focus: derived_focus,
        decisions: Vec::new(),
        ruled_out: prev.map(|p| p.ruled_out.clone()).unwrap_or_default(),
        open: prev.map(|p| p.open.clone()).unwrap_or_default(),
        made_by: DETERMINISTIC_MADE_BY.to_string(),
    }
}

/// Advances a stream to a new [`Keyframe`] anchored at `through_seq`.
///
/// Guarantees:
/// - `through_seq` never moves backward before `prev.through_seq`.
/// - `stream_id` matches `prev.stream_id` when `prev` is present.
/// - Every active [`LockedInvariant`] on `prev` is mechanically carried forward verbatim.
/// - Prior [`SignedDecision`]s are preserved and any `draft.decisions` (including `supersedes`)
///   are applied atomically.
/// - `ruled_out` and `open` lists are deduplicated and capped at [`MAX_LIST_ITEMS`] (keeping newest).
pub fn advance_keyframe(
    prev: Option<&Keyframe>,
    id: impl Into<String>,
    stream_id: impl Into<String>,
    draft: KeyframeDraft,
    through_seq: u64,
    now: &str,
) -> Result<Keyframe, KeyframeError> {
    let id = check_non_empty("keyframe.id", id.into())?;
    let stream_id = check_non_empty("keyframe.stream_id", stream_id.into())?;
    let made_by = check_non_empty("draft.made_by", draft.made_by)?;
    let created_at = check_non_empty("now", now.to_string())?;
    if draft.focus.contains('\0') {
        return Err(KeyframeError::NulByte {
            field: "draft.focus",
        });
    }

    if let Some(earlier) = prev {
        if earlier.stream_id != stream_id {
            return Err(KeyframeError::StreamMismatch {
                prev: earlier.stream_id.clone(),
                next: stream_id,
            });
        }
        if through_seq < earlier.through_seq {
            return Err(KeyframeError::NonMonotonicSeq {
                prev: earlier.through_seq,
                next: through_seq,
            });
        }
    }

    let focus_trimmed = draft.focus.trim();
    let focus = if focus_trimmed.is_empty() {
        prev.map(|p| p.focus.clone()).unwrap_or_default()
    } else {
        truncate_chars(focus_trimmed, MAX_FOCUS_CHARS)
    };

    let invariants = prev
        .map(|p| {
            p.invariants
                .iter()
                .filter(|inv| inv.active)
                .take(MAX_ACTIVE_INVARIANTS)
                .cloned()
                .collect()
        })
        .unwrap_or_default();

    let decisions = prev.map(|p| p.decisions.clone()).unwrap_or_default();

    let mut next = Keyframe {
        id,
        stream_id,
        through_seq,
        through_item_id: None,
        invariants,
        focus,
        decisions,
        ruled_out: normalize_capped_list(draft.ruled_out, "draft.ruled_out")?,
        open: normalize_capped_list(draft.open, "draft.open")?,
        made_by,
        created_at,
    };

    for patch in draft.decisions {
        record_decision(&mut next, patch.decision, patch.supersedes.as_deref())?;
    }

    Ok(next)
}

fn normalize_capped_list(
    raw: Vec<String>,
    field: &'static str,
) -> Result<Vec<String>, KeyframeError> {
    let mut cleaned = Vec::new();
    for entry in raw {
        if entry.contains('\0') {
            return Err(KeyframeError::NulByte { field });
        }
        let trimmed = entry.trim();
        if !trimmed.is_empty() {
            cleaned.push(truncate_chars(trimmed, MAX_INVARIANT_CHARS));
        }
    }
    // Keep newest occurrence on duplicates, preserving chronological order.
    let mut seen: HashSet<String> = HashSet::new();
    let mut deduped_rev = Vec::new();
    for entry in cleaned.into_iter().rev() {
        let key = entry.to_ascii_lowercase();
        if seen.insert(key) {
            deduped_rev.push(entry);
            if deduped_rev.len() >= MAX_LIST_ITEMS {
                break;
            }
        }
    }
    deduped_rev.reverse();
    Ok(deduped_rev)
}
