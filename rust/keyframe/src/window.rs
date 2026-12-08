use std::collections::BTreeSet;

use crate::types::{ItemPriority, Keyframe, SelectedWindow, StreamItem, WindowBudget};

const MAX_ITEM_SNIPPET_CHARS: usize = 1_600;

/// Selects which items in `tail_items` (`seq > keyframe.through_seq`) fit within `budget`.
///
/// Selection guarantees:
/// 1. Always retains at least `budget.min_tail_items` newest eligible items verbatim so a
///    dense keyframe can never starve recent context to zero.
/// 2. Prioritizes [`ItemPriority::High`] items (newest-first) ahead of [`ItemPriority::Normal`]
///    items (newest-first) within the remaining character budget.
/// 3. Returns `included_indices` sorted in strict chronological order so callers using direct
///    Messages APIs can keep their native message structs untouched.
pub fn select_window(
    keyframe: Option<&Keyframe>,
    shared_anchors: &[&Keyframe],
    tail_items: &[StreamItem<'_>],
    budget: WindowBudget,
) -> SelectedWindow {
    let floor_seq = keyframe.map_or(0, |kf| kf.through_seq);
    let mut eligible: Vec<(usize, &StreamItem<'_>)> = tail_items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.seq > floor_seq && !item.text.trim().is_empty())
        .collect();
    eligible.sort_by_key(|(idx, item)| (item.seq, *idx));

    let preamble_chars = format_preamble_markdown(keyframe, shared_anchors).chars().count();
    let max_items = budget.max_tail_items.max(budget.min_tail_items);

    if eligible.is_empty() || max_items == 0 {
        return SelectedWindow {
            included_indices: Vec::new(),
            included_from_seq: None,
            omitted_count: eligible.len(),
            approx_chars: preamble_chars,
        };
    }

    let mut chosen_pos: BTreeSet<usize> = BTreeSet::new();
    let mut used_chars = preamble_chars;

    // 1. Guaranteed floor: newest `min_tail_items` eligible items are always kept.
    let floor_count = budget.min_tail_items.min(eligible.len());
    let floor_start = eligible.len().saturating_sub(floor_count);
    for (pos, (_, item)) in eligible.iter().enumerate().skip(floor_start) {
        chosen_pos.insert(pos);
        used_chars = used_chars.saturating_add(rendered_item_chars(item));
    }

    // 2. High-priority items (newest-first) within remaining budget.
    for (pos, (_, item)) in eligible.iter().enumerate().rev() {
        if chosen_pos.len() >= max_items {
            break;
        }
        if item.priority != ItemPriority::High || chosen_pos.contains(&pos) {
            continue;
        }
        let cost = rendered_item_chars(item);
        if used_chars.saturating_add(cost) <= budget.max_total_chars {
            chosen_pos.insert(pos);
            used_chars = used_chars.saturating_add(cost);
        }
    }

    // 3. Normal-priority items (newest-first) within remaining budget.
    for (pos, (_, item)) in eligible.iter().enumerate().rev() {
        if chosen_pos.len() >= max_items {
            break;
        }
        if item.priority != ItemPriority::Normal || chosen_pos.contains(&pos) {
            continue;
        }
        let cost = rendered_item_chars(item);
        if used_chars.saturating_add(cost) <= budget.max_total_chars {
            chosen_pos.insert(pos);
            used_chars = used_chars.saturating_add(cost);
        }
    }

    let mut included_indices = Vec::with_capacity(chosen_pos.len());
    let mut included_from_seq = None;
    for pos in &chosen_pos {
        if let Some((orig_idx, item)) = eligible.get(*pos) {
            if included_from_seq.is_none() {
                included_from_seq = Some(item.seq);
            }
            included_indices.push(*orig_idx);
        }
    }

    let omitted_count = eligible.len().saturating_sub(included_indices.len());
    SelectedWindow {
        included_indices,
        included_from_seq,
        omitted_count,
        approx_chars: used_chars,
    }
}

/// Formats `shared_anchors`, `keyframe`, and the selected `tail_items` as clean markdown
/// suitable for CLI harnesses or a single preamble block.
pub fn format_window_markdown(
    keyframe: Option<&Keyframe>,
    shared_anchors: &[&Keyframe],
    tail_items: &[StreamItem<'_>],
    selection: &SelectedWindow,
) -> String {
    let mut out = format_preamble_markdown(keyframe, shared_anchors);

    if !selection.included_indices.is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("## Recent History\n");
        if selection.omitted_count > 0 {
            out.push_str(&format!(
                "_(Omitted {} earlier item(s) to fit window budget; query archive if needed.)_\n",
                selection.omitted_count
            ));
        }
        for &idx in &selection.included_indices {
            if let Some(item) = tail_items.get(idx) {
                let snippet = clip_item_text(item.text);
                out.push_str(&format!("- [#{} {}]: {}\n", item.seq, item.author, snippet));
            }
        }
    }

    out.trim_end().to_string()
}

fn format_preamble_markdown(keyframe: Option<&Keyframe>, shared_anchors: &[&Keyframe]) -> String {
    let mut sections: Vec<String> = Vec::new();

    // 1. Locked Invariants (shared anchors first, then stream's own — always verbatim).
    let mut inv_lines: Vec<String> = Vec::new();
    for anchor in shared_anchors {
        for inv in anchor.active_invariants() {
            inv_lines.push(format!("- [{}] {}", inv.id, inv.text));
        }
    }
    if let Some(kf) = keyframe {
        for inv in kf.active_invariants() {
            inv_lines.push(format!("- [{}] {}", inv.id, inv.text));
        }
    }
    if !inv_lines.is_empty() {
        sections.push(format!("## Locked Invariants\n{}", inv_lines.join("\n")));
    }

    // 2. Focus.
    if let Some(kf) = keyframe {
        if !kf.focus.trim().is_empty() {
            sections.push(format!("## Focus\n{}", kf.focus.trim()));
        }
    }

    // 3. Active Signed Decisions (shared anchors first, then stream's own).
    let mut dec_lines: Vec<String> = Vec::new();
    for anchor in shared_anchors {
        for dec in anchor.active_decisions() {
            dec_lines.push(format_decision_line(dec));
        }
    }
    if let Some(kf) = keyframe {
        for dec in kf.active_decisions() {
            dec_lines.push(format_decision_line(dec));
        }
    }
    if !dec_lines.is_empty() {
        sections.push(format!("## Active Decisions\n{}", dec_lines.join("\n")));
    }

    // 4. Ruled Out & Open (stream's own keyframe).
    if let Some(kf) = keyframe {
        if !kf.ruled_out.is_empty() {
            let lines: Vec<String> = kf.ruled_out.iter().map(|r| format!("- {r}")).collect();
            sections.push(format!("## Ruled Out\n{}", lines.join("\n")));
        }
        if !kf.open.is_empty() {
            let lines: Vec<String> = kf.open.iter().map(|o| format!("- {o}")).collect();
            sections.push(format!("## Open\n{}", lines.join("\n")));
        }
    }

    if sections.is_empty() {
        String::new()
    } else {
        let mut joined = sections.join("\n\n");
        joined.push('\n');
        joined
    }
}

fn format_decision_line(dec: &crate::types::SignedDecision) -> String {
    let signers = if dec.signed_by.is_empty() {
        String::new()
    } else {
        format!(" [{}]", dec.signed_by.join(", "))
    };
    format!(
        "- **{}** ({}): {} — {}{}",
        dec.topic, dec.id, dec.choice, dec.rationale, signers
    )
}

fn rendered_item_chars(item: &StreamItem<'_>) -> usize {
    let text_len = item.text.trim().chars().count().min(MAX_ITEM_SNIPPET_CHARS);
    text_len
        .saturating_add(item.author.chars().count())
        .saturating_add(16)
}

fn clip_item_text(raw: &str) -> String {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count <= MAX_ITEM_SNIPPET_CHARS {
        return trimmed.to_string();
    }
    let mut out: String = trimmed.chars().take(MAX_ITEM_SNIPPET_CHARS).collect();
    out.push('…');
    out
}
