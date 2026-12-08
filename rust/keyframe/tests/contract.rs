use keyframe::{
    advance_keyframe, build_fold_prompt, fold_deterministic, format_window_markdown,
    keyframe_status, lock_invariant, parse_fold_draft, record_decision, revoke_invariant,
    select_window, ItemPriority, Keyframe, KeyframeDraft, KeyframeError, KeyframeStatus,
    LockAuthority, LockedInvariant, SelectedWindow, SignedDecision, StreamItem, WindowBudget,
    DETERMINISTIC_MADE_BY, MAX_ACTIVE_INVARIANTS, MAX_INVARIANT_CHARS, MAX_LIST_ITEMS,
};

fn inv(id: &str, text: &str, locked_by: &str, owner_locked: bool) -> LockedInvariant {
    LockedInvariant {
        id: id.into(),
        text: text.into(),
        locked_by: locked_by.into(),
        owner_locked,
        source_ref: Some("spec.md#invariants".into()),
        active: true,
    }
}

fn dec(id: &str, topic: &str, choice: &str, rationale: &str) -> SignedDecision {
    SignedDecision {
        id: id.into(),
        topic: topic.into(),
        choice: choice.into(),
        rationale: rationale.into(),
        signed_by: vec!["human".into()],
        source_ref: Some("edge-1".into()),
        created_at: "2026-12-07T19:00:00Z".into(),
        superseded_by: None,
    }
}

#[test]
fn locked_invariants_survive_advance_and_enforce_monotonic_owner_lock() -> Result<(), KeyframeError>
{
    let mut kf1 = Keyframe::empty_anchor("kf-1", "node:lead", DETERMINISTIC_MADE_BY, "2026-12-07T19:00:00Z")?;
    lock_invariant(&mut kf1, inv("inv-1", "Never mutate core from desktop", "human", true))?;
    lock_invariant(&mut kf1, inv("inv-2", "Use rusqlite bundled", "node-1", false))?;

    // Agent cannot revoke owner-locked invariant.
    let agent = LockAuthority::Scoped {
        actor_id: "node-1",
        can_revoke_ids: &[],
    };
    assert_eq!(
        revoke_invariant(&mut kf1, "inv-1", agent),
        Err(KeyframeError::AuthorityDenied { id: "inv-1".into() })
    );

    // Stranger cannot revoke node-1's invariant.
    let stranger = LockAuthority::Scoped {
        actor_id: "node-2",
        can_revoke_ids: &[],
    };
    assert_eq!(
        revoke_invariant(&mut kf1, "inv-2", stranger),
        Err(KeyframeError::AuthorityDenied { id: "inv-2".into() })
    );

    // Parent listing node-1 in `can_revoke_ids` CAN revoke node-1's non-owner lock.
    let parent = LockAuthority::Scoped {
        actor_id: "node-root",
        can_revoke_ids: &["node-1"],
    };
    revoke_invariant(&mut kf1, "inv-2", parent)?;

    // Advancing carries forward ONLY active invariants verbatim.
    let draft = KeyframeDraft {
        focus: "Ship Slice 1".into(),
        decisions: Vec::new(),
        ruled_out: vec!["bolting on sqlx".into()],
        open: vec!["wire claude.rs context fill".into()],
        made_by: "anchored-llm-v1".into(),
    };
    let kf2 = advance_keyframe(Some(&kf1), "kf-2", "node:lead", draft, 42, "2026-12-07T19:30:00Z")?;
    assert_eq!(kf2.through_seq, 42);
    assert_eq!(kf2.invariants.len(), 1);
    assert_eq!(
        kf2.invariants.first().map(|i| i.text.as_str()),
        Some("Never mutate core from desktop")
    );

    // Owner CAN revoke an owner-locked invariant.
    let mut kf2_mut = kf2;
    revoke_invariant(&mut kf2_mut, "inv-1", LockAuthority::Owner)?;
    assert_eq!(kf2_mut.active_invariants().count(), 0);
    Ok(())
}

#[test]
fn invariant_validation_and_caps() -> Result<(), KeyframeError> {
    let mut kf = Keyframe::empty_anchor("kf-1", "board:main", DETERMINISTIC_MADE_BY, "2026-12-07T19:00:00Z")?;

    // Rejects overly long invariant.
    let too_long = "x".repeat(MAX_INVARIANT_CHARS + 1);
    assert!(matches!(
        lock_invariant(&mut kf, inv("inv-big", &too_long, "human", true)),
        Err(KeyframeError::InvariantTooLong { .. })
    ));

    // Rejects NUL byte & blank text.
    assert!(matches!(
        lock_invariant(&mut kf, inv("inv-nul", "bad\0text", "human", true)),
        Err(KeyframeError::NulByte { .. })
    ));
    assert!(matches!(
        lock_invariant(&mut kf, inv("inv-blank", "   ", "human", true)),
        Err(KeyframeError::EmptyText { .. })
    ));

    // Enforces active cap of MAX_ACTIVE_INVARIANTS.
    for i in 0..MAX_ACTIVE_INVARIANTS {
        lock_invariant(&mut kf, inv(&format!("inv-{i}"), &format!("rule {i}"), "human", true))?;
    }
    assert!(matches!(
        lock_invariant(&mut kf, inv("inv-overflow", "one too many", "human", true)),
        Err(KeyframeError::InvariantCapReached { .. })
    ));
    Ok(())
}

#[test]
fn advance_enforces_monotonic_seq_and_stream_match_and_list_caps() -> Result<(), KeyframeError> {
    let kf1 = advance_keyframe(
        None,
        "kf-1",
        "node:a",
        KeyframeDraft {
            focus: "Initial".into(),
            decisions: Vec::new(),
            ruled_out: Vec::new(),
            open: Vec::new(),
            made_by: DETERMINISTIC_MADE_BY.into(),
        },
        10,
        "2026-12-07T19:00:00Z",
    )?;

    // Rejects backward seq.
    let back = advance_keyframe(
        Some(&kf1),
        "kf-bad",
        "node:a",
        KeyframeDraft {
            focus: "Rewind".into(),
            decisions: Vec::new(),
            ruled_out: Vec::new(),
            open: Vec::new(),
            made_by: DETERMINISTIC_MADE_BY.into(),
        },
        9,
        "2026-12-07T19:05:00Z",
    );
    assert_eq!(back, Err(KeyframeError::NonMonotonicSeq { prev: 10, next: 9 }));

    // Rejects stream mismatch.
    let mismatch = advance_keyframe(
        Some(&kf1),
        "kf-bad2",
        "node:b",
        KeyframeDraft {
            focus: "Wrong stream".into(),
            decisions: Vec::new(),
            ruled_out: Vec::new(),
            open: Vec::new(),
            made_by: DETERMINISTIC_MADE_BY.into(),
        },
        12,
        "2026-12-07T19:05:00Z",
    );
    assert!(matches!(mismatch, Err(KeyframeError::StreamMismatch { .. })));

    // Caps `ruled_out` keeping newest deduplicated entries.
    let many: Vec<String> = (0..(MAX_LIST_ITEMS + 10)).map(|i| format!("attempt-{i}")).collect();
    let kf2 = advance_keyframe(
        Some(&kf1),
        "kf-2",
        "node:a",
        KeyframeDraft {
            focus: "Next".into(),
            decisions: Vec::new(),
            ruled_out: many,
            open: Vec::new(),
            made_by: DETERMINISTIC_MADE_BY.into(),
        },
        20,
        "2026-12-07T19:10:00Z",
    )?;
    assert_eq!(kf2.ruled_out.len(), MAX_LIST_ITEMS);
    assert_eq!(kf2.ruled_out.last().map(String::as_str), Some("attempt-34"));
    Ok(())
}

#[test]
fn signed_decisions_supersede_atomically_and_reject_double_supersede() -> Result<(), KeyframeError>
{
    let mut kf = Keyframe::empty_anchor("kf-1", "board:main", DETERMINISTIC_MADE_BY, "2026-12-07T19:00:00Z")?;
    record_decision(&mut kf, dec("dec-1", "HTTP framework", "Express", "Initial prototype"), None)?;
    record_decision(
        &mut kf,
        dec("dec-2", "HTTP framework", "Fastify", "2x faster schema validation"),
        Some("dec-1"),
    )?;

    let active: Vec<&str> = kf.active_decisions().map(|d| d.id.as_str()).collect();
    assert_eq!(active, vec!["dec-2"]);
    assert_eq!(
        kf.decisions.first().and_then(|d| d.superseded_by.as_deref()),
        Some("dec-2")
    );

    // Double-superseding dec-1 fails cleanly.
    let dup = record_decision(
        &mut kf,
        dec("dec-3", "HTTP framework", "Axum", "Rust rewrite"),
        Some("dec-1"),
    );
    assert_eq!(
        dup,
        Err(KeyframeError::DecisionAlreadySuperseded {
            id: "dec-1".into(),
            by: "dec-2".into(),
        })
    );
    Ok(())
}

#[test]
fn select_window_guarantees_min_tail_and_prioritizes_high_items_chronologically() -> Result<(), KeyframeError>
{
    let mut board = Keyframe::empty_anchor("kf-b", "board:1", DETERMINISTIC_MADE_BY, "2026-12-07T18:00:00Z")?;
    lock_invariant(&mut board, inv("inv-b", "Board invariant: zero unsafe code", "human", true))?;

    let mut kf = Keyframe::empty_anchor("kf-1", "node:1", DETERMINISTIC_MADE_BY, "2026-12-07T19:00:00Z")?;
    kf.through_seq = 10;
    kf.focus = "Implement keyframe window".into();

    let filler = "routine tool chatter ".repeat(40); // ~840 chars each
    let tail = vec![
        StreamItem { seq: 9, author: "human", text: "before keyframe", priority: ItemPriority::High, at: "2026-12-07T18:50:00Z" },
        StreamItem { seq: 11, author: "human", text: "Critical requirement: keep API pure", priority: ItemPriority::High, at: "2026-12-07T19:01:00Z" },
        StreamItem { seq: 12, author: "agent", text: &filler, priority: ItemPriority::Normal, at: "2026-12-07T19:02:00Z" },
        StreamItem { seq: 13, author: "agent", text: &filler, priority: ItemPriority::Normal, at: "2026-12-07T19:03:00Z" },
        StreamItem { seq: 14, author: "agent", text: "Latest step A", priority: ItemPriority::Normal, at: "2026-12-07T19:04:00Z" },
        StreamItem { seq: 15, author: "agent", text: "Latest step B", priority: ItemPriority::Normal, at: "2026-12-07T19:05:00Z" },
    ];

    // Tight budget: enough for preamble + min 2 newest + High seq 11, NOT enough for both huge Normal items.
    let budget = WindowBudget {
        max_total_chars: 700,
        min_tail_items: 2,
        max_tail_items: 4,
    };
    let sel = select_window(Some(&kf), &[&board], &tail, budget);

    // Must exclude seq 9 (<= through_seq), include High seq 11 + guaranteed floor seq 14 & 15 in chronological order.
    let seqs: Vec<u64> = sel
        .included_indices
        .iter()
        .filter_map(|&i| tail.get(i).map(|item| item.seq))
        .collect();
    assert_eq!(seqs, vec![11, 14, 15]);
    assert_eq!(sel.included_from_seq, Some(11));
    assert_eq!(sel.omitted_count, 2);

    let md = format_window_markdown(Some(&kf), &[&board], &tail, &sel);
    assert!(md.contains("Board invariant: zero unsafe code"));
    assert!(md.contains("Critical requirement: keep API pure"));
    assert!(md.contains("Omitted 2 earlier item(s)"));

    // CleanRoom (no shared anchors) omits board invariants completely.
    let clean_md = format_window_markdown(Some(&kf), &[], &[], &SelectedWindow::empty());
    assert!(!clean_md.contains("Board invariant"));
    Ok(())
}

#[test]
fn budget_scales_dynamically_by_model_context_tokens() {
    let qwen_64k = WindowBudget::for_context_tokens(Some(65_536));
    let claude_200k = WindowBudget::for_context_tokens(Some(200_000));
    let gemini_1m = WindowBudget::for_context_tokens(Some(1_000_000));
    assert!(qwen_64k.max_total_chars < claude_200k.max_total_chars);
    assert!(claude_200k.max_total_chars < gemini_1m.max_total_chars);
    assert!(qwen_64k.min_tail_items >= 2);
}

#[test]
fn fold_prompt_and_parse_round_trip_and_staleness() -> Result<(), KeyframeError> {
    assert_eq!(keyframe_status(None, "anchored-llm-v1"), KeyframeStatus::Missing);

    let items = vec![StreamItem {
        seq: 1,
        author: "human",
        text: "Let's use rusqlite instead of sqlx in Mothership",
        priority: ItemPriority::High,
        at: "2026-12-07T19:00:00Z",
    }];
    let det = fold_deterministic(None, &items, None);
    let kf1 = advance_keyframe(None, "kf-1", "node:1", det, 1, "2026-12-07T19:01:00Z")?;
    assert_eq!(keyframe_status(Some(&kf1), DETERMINISTIC_MADE_BY), KeyframeStatus::Current);
    assert_eq!(keyframe_status(Some(&kf1), "anchored-llm-v1"), KeyframeStatus::Stale);

    let prompt = build_fold_prompt(Some(&kf1), &items, Some("Build shared keyframe crate"), "2026-12-07");
    assert!(prompt.contains("2026-12-07"));
    assert!(prompt.contains("Build shared keyframe crate"));

    let llm_reply = r#"Here is the fold:
```json
{
  "focus": "Ship shared rust/keyframe crate",
  "decisions": [
    {
      "id": "dec-db",
      "topic": "SQLite driver",
      "choice": "Keep keyframe pure with zero SQL dependency",
      "rationale": "Avoids sqlx vs rusqlite conflict across repos",
      "signedBy": ["human", "architect"],
      "sourceRef": "edge-2",
      "supersedes": null
    }
  ],
  "ruledOut": ["Adding sqlx into mothership-store"],
  "open": ["Wire Slice 1 into Mothership"]
}
```"#;
    let draft = parse_fold_draft(llm_reply, "anchored-llm-v1", "2026-12-07T19:15:00Z")?;
    let kf2 = advance_keyframe(Some(&kf1), "kf-2", "node:1", draft, 2, "2026-12-07T19:15:00Z")?;
    assert_eq!(keyframe_status(Some(&kf2), "anchored-llm-v1"), KeyframeStatus::Current);
    assert_eq!(kf2.active_decisions().count(), 1);
    assert_eq!(kf2.ruled_out, vec!["Adding sqlx into mothership-store"]);
    Ok(())
}
