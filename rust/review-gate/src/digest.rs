use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::types::ReviewGate;

/// Computes the deterministic canonical `sha256:<64-hex>` digest of a [`ReviewGate`].
///
/// Serializes via canonical key-sorted JSON (excluding `expires_at` so renewal does not break
/// payload identity, while binding `id`, `scope`, `title`, `summary`, all read-only `artifacts`,
/// all `inputs`, and button labels).
pub fn canonical_digest(gate: &ReviewGate) -> String {
    let val = serde_json::json!({
        "v": 1,
        "id": gate.id,
        "scope": gate.scope,
        "title": gate.title,
        "summary": gate.summary,
        "artifacts": gate.artifacts,
        "inputs": gate.inputs,
        "approve_label": gate.approve_label,
        "cancel_label": gate.cancel_label,
        "allow_revise": gate.allow_revise,
        "hands_on_only": gate.hands_on_only,
    });
    let mut buf = Vec::with_capacity(512);
    write_canonical_json(&val, &mut buf);
    let hash = Sha256::digest(&buf);
    let mut hex = String::with_capacity(7 + 64);
    hex.push_str("sha256:");
    for b in hash {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{b:02x}").ok();
    }
    hex
}

/// Constant-time string equality (fails closed on empty strings).
pub fn constant_time_str_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.is_empty() || ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn write_canonical_json(val: &Value, out: &mut Vec<u8>) {
    match val {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::Number(n) => out.extend_from_slice(n.to_string().as_bytes()),
        Value::String(s) => {
            if let Ok(encoded) = serde_json::to_vec(s) {
                out.extend_from_slice(&encoded);
            }
        }
        Value::Array(items) => {
            out.push(b'[');
            for (idx, item) in items.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                write_canonical_json(item, out);
            }
            out.push(b']');
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            out.push(b'{');
            for (idx, k) in keys.iter().enumerate() {
                if idx > 0 {
                    out.push(b',');
                }
                if let Ok(encoded) = serde_json::to_vec(k) {
                    out.extend_from_slice(&encoded);
                }
                out.push(b':');
                if let Some(v) = map.get(*k) {
                    write_canonical_json(v, out);
                }
            }
            out.push(b'}');
        }
    }
}
