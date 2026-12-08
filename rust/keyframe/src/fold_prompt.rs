use serde::Deserialize;

use crate::types::{
    check_non_empty, DecisionDraft, Keyframe, KeyframeDraft, KeyframeError, SignedDecision,
    StreamItem,
};

/// Builds a pure anchored-fold prompt for any LLM client (zero HTTP/model coupling).
///
/// Only the raw new span `(prev.through_seq + 1)..=now` is included. Locked invariants
/// are shown as read-only context because [`crate::advance_keyframe`] carries them forward
/// mechanically.
pub fn build_fold_prompt(
    prev: Option<&Keyframe>,
    new_items: &[StreamItem<'_>],
    focus: Option<&str>,
    today_iso: &str,
) -> String {
    let mut out = String::new();
    out.push_str(
        "Update the structured Keyframe by merging ONLY the new stream items below into the previous Keyframe.\n",
    );
    out.push_str(&format!(
        "Today's date is {today_iso}. Convert any relative dates (\"yesterday\", \"last week\") into absolute YYYY-MM-DD dates.\n"
    ));
    out.push_str(
        "Do NOT repeat or rewrite Locked Invariants (they are preserved mechanically). Do NOT invent file paths or facts not present below.\n\n",
    );

    if let Some(goal) = focus.map(str::trim).filter(|s| !s.is_empty()) {
        out.push_str(&format!("Explicit next focus requested: {goal}\n\n"));
    }

    if let Some(earlier) = prev {
        out.push_str("Previous Keyframe:\n");
        if !earlier.focus.trim().is_empty() {
            out.push_str(&format!("- Focus: {}\n", earlier.focus.trim()));
        }
        let invs: Vec<&str> = earlier
            .active_invariants()
            .map(|i| i.text.as_str())
            .collect();
        if !invs.is_empty() {
            out.push_str(&format!("- Locked Invariants (read-only): {}\n", invs.join(" | ")));
        }
        let decs: Vec<String> = earlier
            .active_decisions()
            .map(|d| format!("{} ({}: {})", d.id, d.topic, d.choice))
            .collect();
        if !decs.is_empty() {
            out.push_str(&format!("- Active Decisions: {}\n", decs.join("; ")));
        }
        if !earlier.ruled_out.is_empty() {
            out.push_str(&format!("- Ruled Out: {}\n", earlier.ruled_out.join("; ")));
        }
        if !earlier.open.is_empty() {
            out.push_str(&format!("- Open: {}\n", earlier.open.join("; ")));
        }
        out.push('\n');
    }

    out.push_str("New stream items since previous Keyframe:\n");
    for item in new_items {
        out.push_str(&format!(
            "- [#{} {} @ {}]: {}\n",
            item.seq,
            item.author,
            item.at,
            item.text.trim()
        ));
    }

    out.push_str(
        "\nRespond with STRICT JSON only (no prose outside the JSON object):\n\
         {\n\
           \"focus\": \"1-2 sentences on current goal & scope\",\n\
           \"decisions\": [\n\
             { \"id\": \"dec-slug\", \"topic\": \"short topic\", \"choice\": \"what was settled\", \"rationale\": \"why\", \"signedBy\": [\"actor\"], \"sourceRef\": null, \"supersedes\": null }\n\
           ],\n\
           \"ruledOut\": [\"failed or rejected path + brief reason\"],\n\
           \"open\": [\"concrete next step or unresolved question\"]\n\
         }\n",
    );
    out
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFoldPayload {
    #[serde(default)]
    focus: String,
    #[serde(default)]
    decisions: Vec<RawFoldDecision>,
    #[serde(default)]
    ruled_out: Vec<String>,
    #[serde(default)]
    open: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct RawFoldDecision {
    id: String,
    topic: String,
    choice: String,
    rationale: String,
    #[serde(default)]
    signed_by: Vec<String>,
    #[serde(default)]
    source_ref: Option<String>,
    #[serde(default)]
    supersedes: Option<String>,
}

/// Parses an LLM's JSON response (raw or wrapped in a markdown code fence) into a
/// validated [`KeyframeDraft`] ready for [`crate::advance_keyframe`].
pub fn parse_fold_draft(
    raw: &str,
    made_by: impl Into<String>,
    now: &str,
) -> Result<KeyframeDraft, KeyframeError> {
    let made_by = check_non_empty("made_by", made_by.into())?;
    let created_at = check_non_empty("now", now.to_string())?;
    let json_slice = extract_json_object(raw).ok_or_else(|| KeyframeError::InvalidFoldJson {
        reason: "no JSON object found in fold response".to_string(),
    })?;

    let payload: RawFoldPayload =
        serde_json::from_str(json_slice).map_err(|err| KeyframeError::InvalidFoldJson {
            reason: err.to_string(),
        })?;

    let mut decisions = Vec::with_capacity(payload.decisions.len());
    for d in payload.decisions {
        decisions.push(DecisionDraft {
            decision: SignedDecision {
                id: d.id,
                topic: d.topic,
                choice: d.choice,
                rationale: d.rationale,
                signed_by: d.signed_by,
                source_ref: d.source_ref,
                created_at: created_at.clone(),
                superseded_by: None,
            },
            supersedes: d.supersedes.and_then(|s| {
                let t = s.trim();
                if t.is_empty() {
                    None
                } else {
                    Some(t.to_string())
                }
            }),
        });
    }

    Ok(KeyframeDraft {
        focus: payload.focus,
        decisions,
        ruled_out: payload.ruled_out,
        open: payload.open,
        made_by,
    })
}

fn extract_json_object(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let start = trimmed.find('{')?;
    let end = trimmed.rfind('}')?;
    if end < start {
        return None;
    }
    trimmed.get(start..=end)
}
