//! Multi-encoding secret scrubbing and bounded, rolling-overlap streaming log pumps.
//!
//! Pure synchronous helpers with zero external dependencies and zero `unsafe`.

use std::fmt::Write as _;
use std::fs;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::thread;

fn encode_base64_table(input: &[u8], table: &[u8; 64], pad: bool) -> String {
    let mut out = String::with_capacity(input.len().div_ceil(3) * 4);
    for chunk in input.chunks(3) {
        let b0 = chunk.first().copied().unwrap_or(0);
        let b1 = chunk.get(1).copied().unwrap_or(0);
        let b2 = chunk.get(2).copied().unwrap_or(0);
        if let Some(&ch) = table.get((b0 >> 2) as usize) {
            out.push(ch as char);
        }
        if let Some(&ch) = table.get((((b0 & 0x03) << 4) | (b1 >> 4)) as usize) {
            out.push(ch as char);
        }
        if chunk.len() > 1 {
            if let Some(&ch) = table.get((((b1 & 0x0f) << 2) | (b2 >> 6)) as usize) {
                out.push(ch as char);
            }
        } else if pad {
            out.push('=');
        }
        if chunk.len() > 2 {
            if let Some(&ch) = table.get((b2 & 0x3f) as usize) {
                out.push(ch as char);
            }
        } else if pad {
            out.push('=');
        }
    }
    out
}

fn percent_encode_secret(input: &str, uppercase: bool) -> String {
    let mut out = String::with_capacity(input.len());
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else if uppercase {
            let _ignored = write!(&mut out, "%{b:02X}");
        } else {
            let _ignored = write!(&mut out, "%{b:02x}");
        }
    }
    out
}

fn json_escape_inner(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ignored = write!(&mut out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// Builds the sorted, deduplicated set of encoded representations (longest-first) for every
/// secret value of length >= 4: raw, standard & URL-safe base64 (padded & unpadded),
/// offset-shifted inner base64 substrings (catching `Basic base64("user:"+tok)`), RFC 3986
/// percent-encoded (upper & lower hex), and JSON-escaped forms.
pub fn build_secret_needles(secrets: &[&str]) -> Vec<String> {
    const B64_STD: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const B64_URL: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

    let mut needles: Vec<String> = Vec::new();
    for raw in secrets {
        let trimmed = raw.trim();
        if trimmed.len() < 4 {
            continue;
        }
        needles.push(trimmed.to_string());
        let bytes = trimmed.as_bytes();
        let std_pad = encode_base64_table(bytes, B64_STD, true);
        let std_nopad = encode_base64_table(bytes, B64_STD, false);
        let url_pad = encode_base64_table(bytes, B64_URL, true);
        let url_nopad = encode_base64_table(bytes, B64_URL, false);
        let pct_up = percent_encode_secret(trimmed, true);
        let pct_lo = percent_encode_secret(trimmed, false);
        let json_esc = json_escape_inner(trimmed);
        for v in [
            std_pad, std_nopad, url_pad, url_nopad, pct_up, pct_lo, json_esc,
        ] {
            if v.len() >= 4 && v != trimmed {
                needles.push(v);
            }
        }
        if bytes.len() >= 6 && bytes.len() % 3 != 0 {
            let aligned_len = bytes.len() - (bytes.len() % 3);
            if let Some(prefix) = bytes.get(..aligned_len) {
                for table in [B64_STD, B64_URL] {
                    let enc = encode_base64_table(prefix, table, false);
                    if enc.len() >= 8 {
                        needles.push(enc);
                    }
                }
            }
        }
        if bytes.len() >= 9 {
            for prefix_len in [1usize, 2usize] {
                let mut shifted = vec![0u8; prefix_len];
                shifted.extend_from_slice(bytes);
                let full_std = encode_base64_table(&shifted, B64_STD, false);
                let full_url = encode_base64_table(&shifted, B64_URL, false);
                for full in [full_std, full_url] {
                    if let Some(inner) = full.get(4..full.len().saturating_sub(2)) {
                        if inner.len() >= 8 {
                            needles.push(inner.to_string());
                        }
                    }
                }
            }
        }
    }
    needles.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    needles.dedup();
    needles
}

/// Scrubs raw, standard/URL-safe base64 (padded, unpadded, & offset-shifted), JSON-escaped,
/// and RFC 3986 percent-encoded representations of every secret value (len >= 4) from `text`.
pub fn scrub_secrets_multi_encoding(text: &str, secrets: &[&str]) -> String {
    if text.is_empty() || secrets.is_empty() {
        return text.to_string();
    }
    let needles = build_secret_needles(secrets);
    let mut out = text.to_string();
    for needle in &needles {
        if out.contains(needle.as_str()) {
            out = out.replace(needle.as_str(), "[REDACTED]");
        }
    }
    out
}

/// Spawns a background streaming log-scrubbing pump for long-lived supervised subprocesses.
///
/// - Opens `log_path` ONCE upfront with creation-time `0600` permissions (Unix).
/// - Retains a rolling overlap window (`max_needle_len - 1`) across read chunks so secrets
///   straddling chunk boundaries are never leaked unredacted.
/// - Caps disk usage at `10 MiB` via in-place truncation.
pub fn spawn_scrubbed_log_pump<R: Read + Send + 'static>(
    mut reader: R,
    log_path: PathBuf,
    secrets: Vec<String>,
) {
    drop(thread::spawn(move || {
        const READ_CHUNK: usize = 8192;
        const MAX_LOG_BYTES: u64 = 10 * 1024 * 1024;

        let secret_refs: Vec<&str> = secrets.iter().map(String::as_str).collect();
        let needles = build_secret_needles(&secret_refs);
        let has_multiline_needle = needles.iter().any(|n| n.contains('\n') || n.contains('\r'));
        let overlap_bytes = needles
            .first()
            .map(|s| s.len().saturating_sub(1))
            .unwrap_or(0)
            .min(65_536);

        let open_log = || -> io::Result<fs::File> {
            let mut opts = fs::OpenOptions::new();
            opts.create(true).append(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            let f = opts.open(&log_path)?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ignored = f.set_permissions(fs::Permissions::from_mode(0o600));
            }
            Ok(f)
        };

        let Ok(mut file) = open_log() else {
            return;
        };
        let mut written_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
        let mut pending = String::new();
        let mut raw_buf = [0u8; READ_CHUNK];

        let mut flush_text = |text: &str| {
            if text.is_empty() {
                return;
            }
            if written_bytes.saturating_add(text.len() as u64) > MAX_LOG_BYTES {
                if let Ok(mut trunc) = fs::OpenOptions::new()
                    .write(true)
                    .truncate(true)
                    .open(&log_path)
                {
                    let _ignored = trunc.write_all(b"[log truncated at 10 MiB cap]\n");
                    file = trunc;
                    written_bytes = 30;
                }
            }
            if file.write_all(text.as_bytes()).is_ok() {
                let _ignored = file.flush();
                written_bytes = written_bytes.saturating_add(text.len() as u64);
            }
        };

        loop {
            match reader.read(&mut raw_buf) {
                Ok(0) => {
                    if !pending.is_empty() {
                        let final_scrubbed = scrub_secrets_multi_encoding(&pending, &secret_refs);
                        flush_text(&final_scrubbed);
                    }
                    break;
                }
                Ok(n) => {
                    let Some(slice) = raw_buf.get(..n) else {
                        break;
                    };
                    pending.push_str(&String::from_utf8_lossy(slice));
                    let scrubbed = scrub_secrets_multi_encoding(&pending, &secret_refs);
                    if !has_multiline_needle {
                        // When no secret needle contains a newline, a complete `\n`-terminated
                        // line can never straddle a secret with future chunks, so emit complete
                        // lines promptly for live supervised daemon logs.
                        if let Some(last_nl) = scrubbed.rfind('\n') {
                            let split_at = last_nl + 1;
                            if let (Some(emit), Some(rest)) =
                                (scrubbed.get(..split_at), scrubbed.get(split_at..))
                            {
                                flush_text(emit);
                                pending = rest.to_string();
                                continue;
                            }
                        }
                    }
                    if overlap_bytes == 0 {
                        flush_text(&scrubbed);
                        pending.clear();
                    } else if scrubbed.len() > overlap_bytes {
                        let mut cut = scrubbed.len() - overlap_bytes;
                        while cut > 0 && !scrubbed.is_char_boundary(cut) {
                            cut -= 1;
                        }
                        if let (Some(emit), Some(rest)) = (scrubbed.get(..cut), scrubbed.get(cut..))
                        {
                            flush_text(emit);
                            pending = rest.to_string();
                        }
                    } else {
                        pending = scrubbed;
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scrubs_raw_base64_offset_and_url_encoded_variants() {
        let secret = "xoxb-top+secret/val=42";
        let text = concat!(
            "raw=xoxb-top+secret/val=42 ",
            "b64=eG94Yi10b3Arc2VjcmV0L3ZhbD00Mg== ",
            "b64np=eG94Yi10b3Arc2VjcmV0L3ZhbD00Mg ",
            "url_hi=xoxb-top%2Bsecret%2Fval%3D42 ",
            "url_lo=xoxb-top%2bsecret%2fval%3d42"
        );
        let scrubbed = scrub_secrets_multi_encoding(text, &[secret]);
        assert!(!scrubbed.contains("xoxb-top"), "{scrubbed}");
        assert!(!scrubbed.contains("eG94Yi"), "{scrubbed}");
        assert_eq!(scrubbed.matches("[REDACTED]").count(), 5, "{scrubbed}");

        // 40-byte token (40 % 3 == 1) followed by `:x-oauth-basic` in Basic auth base64!
        let ghp = "ghp_0123456789abcdef0123456789abcdef0123";
        let basic = encode_base64_table(
            format!("{ghp}:x-oauth-basic").as_bytes(),
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
            true,
        );
        let scrubbed_basic = scrub_secrets_multi_encoding(&format!("Basic {basic}"), &[ghp]);
        assert!(
            scrubbed_basic.contains("[REDACTED]"),
            "must scrub 3-byte-aligned prefix of Basic auth base64: {scrubbed_basic}"
        );
    }
}
