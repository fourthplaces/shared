//! `egress-policy`: zero-dependency, zero-`unsafe` SSRF host/IP validation, DNS-pinned public
//! HTTPS URL checks, wildcard domain allowlist matching, and multi-encoding secret exfiltration
//! detection.

use std::fmt::{self, Write as _};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr, ToSocketAddrs};
use std::str::FromStr;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// Failure reasons returned by host, URL, and DNS-pinning validation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EgressError {
    InvalidScheme { scheme: String },
    UserInfoForbidden,
    FragmentForbidden,
    MalformedHost { reason: String },
    InternalHostBlocked { host: String },
    RawIpBlocked { host: String },
    DomainNotAllowed { host: String },
    DnsResolutionFailed { host: String, reason: String },
    NonPublicResolvedIp { host: String, ip: IpAddr },
}

impl fmt::Display for EgressError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidScheme { scheme } => {
                write!(f, "egress requires https:// scheme (got `{scheme}`)")
            }
            Self::UserInfoForbidden => write!(f, "egress URL must not contain userinfo (`@`)"),
            Self::FragmentForbidden => write!(f, "egress URL must not contain fragments (`#`)"),
            Self::MalformedHost { reason } => write!(f, "malformed egress host: {reason}"),
            Self::InternalHostBlocked { host } => {
                write!(f, "egress blocked internal hostname `{host}`")
            }
            Self::RawIpBlocked { host } => {
                write!(f, "egress blocked raw IP literal `{host}`")
            }
            Self::DomainNotAllowed { host } => {
                write!(f, "egress host `{host}` is not in the domain allowlist")
            }
            Self::DnsResolutionFailed { host, reason } => {
                write!(f, "egress DNS resolution failed for `{host}`: {reason}")
            }
            Self::NonPublicResolvedIp { host, ip } => {
                write!(f, "egress host `{host}` resolved to non-public IP `{ip}`")
            }
        }
    }
}

impl std::error::Error for EgressError {}

/// Validated hostname pinned to its verified public [`SocketAddr`] targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedHost {
    pub host: String,
    pub port: u16,
    pub addrs: Vec<SocketAddr>,
}

/// Validated public `https://` URL pinned to its verified public [`SocketAddr`] targets.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinnedUrl {
    pub url: String,
    pub host: String,
    pub port: u16,
    pub addrs: Vec<SocketAddr>,
}

/// Returns `true` if IPv4 `octets` belong to any non-public, private, loopback, link-local,
/// CGNAT, documentation, benchmarking, multicast, or reserved address block.
pub const fn is_non_public_v4(octets: [u8; 4]) -> bool {
    let [a, b, c, _d] = octets;
    match a {
        0 => true,                                  // 0.0.0.0/8 (this network / unspecified)
        10 => true,                                 // 10.0.0.0/8 (RFC 1918)
        100 => b >= 64 && b <= 127,                 // 100.64.0.0/10 (RFC 6598 CGNAT)
        127 => true,                                // 127.0.0.0/8 (loopback)
        169 => b == 254,                            // 169.254.0.0/16 (link-local / cloud IMDS)
        172 => b >= 16 && b <= 31,                  // 172.16.0.0/12 (RFC 1918)
        192 => {
            (b == 0 && (c == 0 || c == 2))          // 192.0.0.0/24, 192.0.2.0/24 (TEST-NET-1)
                || (b == 31 && c == 196)            // 192.31.196.0/24 (AS112-v4)
                || (b == 52 && c == 193)            // 192.52.193.0/24 (AMT)
                || (b == 88 && c == 99)             // 192.88.99.0/24 (6to4 relay anycast)
                || b == 168                         // 192.168.0.0/16 (RFC 1918)
        }
        198 => (b == 18 || b == 19) || (b == 51 && c == 100), // 198.18.0.0/15, TEST-NET-2
        203 => b == 0 && c == 113,                  // 203.0.113.0/24 (TEST-NET-3)
        224..=255 => true,                          // multicast (224/4), reserved & broadcast (240/4)
        _ => false,
    }
}

/// Returns `true` if `ip` is loopback, private, link-local, ULA, multicast, reserved,
/// documentation, Teredo, non-public 6to4, non-public IPv4-mapped/compatible, or NAT64.
pub fn is_non_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_non_public_v4(v4.octets()),
        IpAddr::V6(v6) => is_non_public_v6(v6),
    }
}

/// Returns `true` iff `ip` is a globally routable public unicast IP address.
pub fn is_public_routable_ip(ip: IpAddr) -> bool {
    !is_non_public_ip(ip)
}

/// Allowlist-first IPv6 public routability check per IANA IPv6 Global Unicast (`2000::/3`,
/// RFC 4291) and IANA Special-Purpose Address Registry: anything outside `2000::/3` (including
/// loopback, unspecified, multicast, ULA `fc00::/7`, link-local `fe80::/10`, site-local,
/// IPv4-mapped/compatible/translated, NAT64 `64:ff9b::/96`, discard `100::/64`, SRv6 `5f00::/16`)
/// is unconditionally non-public, and special-purpose sub-blocks inside `2000::/3` are excluded.
fn is_non_public_v6(v6: Ipv6Addr) -> bool {
    let [s0, s1, s2, _s3, _s4, _s5, _s6, _s7] = v6.segments();

    // Must fall inside IANA Global Unicast 2000::/3 (0x2000..=0x3fff).
    if (s0 & 0xe000) != 0x2000 {
        return true;
    }
    // 2001::/23 IETF Protocol Assignments (covers Teredo 2001::/32, Benchmarking 2001:2::/48,
    // AMT, AS112, ORCHID 2001:10::/28 & 2001:20::/28, etc.).
    if s0 == 0x2001 && s1 < 0x0200 {
        return true;
    }
    // Documentation 2001:db8::/32 and RFC 9637 documentation 3fff::/20
    if (s0 == 0x2001 && s1 == 0x0db8) || (s0 == 0x3fff && s1 < 0x1000) {
        return true;
    }
    // 6to4 2002::/16 — block if embedded IPv4 is non-public (or untrusted relay)
    if s0 == 0x2002 {
        let embedded = [
            (s1 >> 8) as u8,
            (s1 & 0xff) as u8,
            (s2 >> 8) as u8,
            (s2 & 0xff) as u8,
        ];
        if is_non_public_v4(embedded) {
            return true;
        }
    }
    false
}

/// Returns `true` when `host` parses as a legacy/obfuscated numeric IPv4 representation
/// (e.g. `2130706433`, `0x7f000001`, `0177.0.0.1`, `127.1`).
fn looks_like_numeric_ipv4(host: &str) -> bool {
    let parts: Vec<&str> = host.split('.').collect();
    if parts.is_empty() || parts.len() > 4 {
        return false;
    }
    parts.iter().all(|part| {
        if part.is_empty() {
            return false;
        }
        if let Some(hex) = part.strip_prefix("0x").or_else(|| part.strip_prefix("0X")) {
            !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit())
        } else {
            part.bytes().all(|b| b.is_ascii_digit())
        }
    })
}

/// Normalizes and validates an outbound hostname, rejecting non-ASCII homographs, control/delimiter
/// characters, raw or obfuscated IP literals, single-label hosts, and internal DNS suffixes.
pub fn normalize_and_validate_host(raw_host: &str) -> Result<String, EgressError> {
    let trimmed = raw_host.trim();
    if trimmed.is_empty() {
        return Err(EgressError::MalformedHost {
            reason: "empty host".into(),
        });
    }
    if !trimmed.is_ascii() {
        return Err(EgressError::MalformedHost {
            reason: "non-ASCII characters forbidden in host".into(),
        });
    }
    if trimmed.bytes().any(|b| {
        b.is_ascii_control()
            || b.is_ascii_whitespace()
            || matches!(b, b'@' | b'%' | b'\\' | b'/' | b'?' | b'#' | b':' | b'[' | b']')
    }) {
        return Err(EgressError::MalformedHost {
            reason: format!("forbidden character in host `{trimmed}`"),
        });
    }

    let stripped = trimmed.strip_suffix('.').unwrap_or(trimmed);
    if stripped.is_empty() || stripped.len() > 253 {
        return Err(EgressError::MalformedHost {
            reason: "host length out of bounds".into(),
        });
    }
    let lower = stripped.to_ascii_lowercase();

    if IpAddr::from_str(&lower).is_ok()
        || Ipv4Addr::from_str(&lower).is_ok()
        || looks_like_numeric_ipv4(&lower)
    {
        return Err(EgressError::RawIpBlocked { host: lower });
    }

    if lower == "localhost"
        || lower == "metadata"
        || lower == "metadata.google.internal"
        || lower.ends_with(".localhost")
        || lower.ends_with(".local")
        || lower.ends_with(".localdomain")
        || lower.ends_with(".internal")
        || lower.ends_with(".home.arpa")
        || lower.ends_with(".svc")
        || lower.ends_with(".cluster.local")
    {
        return Err(EgressError::InternalHostBlocked { host: lower });
    }

    if !lower.contains('.') {
        return Err(EgressError::InternalHostBlocked { host: lower });
    }

    for label in lower.split('.') {
        if label.is_empty() || label.len() > 63 {
            return Err(EgressError::MalformedHost {
                reason: format!("invalid DNS label in `{lower}`"),
            });
        }
        if label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        {
            return Err(EgressError::MalformedHost {
                reason: format!("invalid characters in DNS label `{label}`"),
            });
        }
    }

    Ok(lower)
}

/// Checks whether a normalized lowercase hostname matches an allowlist of exact domains
/// (`api.github.com`) or wildcard suffixes (`*.github.com`).
///
/// Fails closed when `allow_domains` is empty. Wildcards match subdomains only (`*.example.com`
/// matches `api.example.com` and `a.b.example.com`, NOT `example.com` and NOT `evilexample.com`).
pub fn domain_matches_allowlist(normalized_host: &str, allow_domains: &[String]) -> bool {
    let host = normalized_host.trim().trim_end_matches('.').to_ascii_lowercase();
    if host.is_empty() || allow_domains.is_empty() {
        return false;
    }
    for raw_pattern in allow_domains {
        let pat = raw_pattern
            .trim()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        if pat.is_empty() {
            continue;
        }
        if let Some(suffix) = pat.strip_prefix("*.") {
            if suffix.is_empty() || suffix.starts_with('.') || !suffix.contains('.') {
                continue;
            }
            if host.len() > suffix.len() + 1 && host.ends_with(suffix) {
                let dot_pos = host.len() - suffix.len() - 1;
                if host.as_bytes().get(dot_pos) == Some(&b'.') {
                    return true;
                }
            }
        } else if host == pat {
            return true;
        }
    }
    false
}

/// Validates `raw_host`, checks an optional domain allowlist (fail-closed if `Some(&[])`),
/// resolves DNS, and verifies that EVERY resolved IP is globally routable public unicast.
pub fn resolve_and_pin_host(
    raw_host: &str,
    port: u16,
    allow_domains: Option<&[String]>,
) -> Result<PinnedHost, EgressError> {
    resolve_and_pin_host_inner(raw_host, port, allow_domains, None)
}

/// Variant of [`resolve_and_pin_host`] bounding DNS lookup wait time to `timeout`.
pub fn resolve_and_pin_host_with_timeout(
    raw_host: &str,
    port: u16,
    allow_domains: Option<&[String]>,
    timeout: Duration,
) -> Result<PinnedHost, EgressError> {
    resolve_and_pin_host_inner(raw_host, port, allow_domains, Some(timeout))
}

fn resolve_and_pin_host_inner(
    raw_host: &str,
    port: u16,
    allow_domains: Option<&[String]>,
    timeout: Option<Duration>,
) -> Result<PinnedHost, EgressError> {
    if port == 0 {
        return Err(EgressError::MalformedHost {
            reason: "port must be non-zero".into(),
        });
    }
    let host = normalize_and_validate_host(raw_host)?;
    if let Some(allowed) = allow_domains {
        if !domain_matches_allowlist(&host, allowed) {
            return Err(EgressError::DomainNotAllowed { host });
        }
    }
    let addrs: Vec<SocketAddr> = if let Some(limit) = timeout {
        if limit.is_zero() {
            return Err(EgressError::DnsResolutionFailed {
                host,
                reason: "DNS resolution deadline exceeded".into(),
            });
        }
        let lookup_host = host.clone();
        let (tx, rx) = mpsc::sync_channel(1);
        drop(thread::spawn(move || {
            let res = (lookup_host.as_str(), port)
                .to_socket_addrs()
                .map(|iter| iter.collect::<Vec<SocketAddr>>())
                .map_err(|e| e.to_string());
            let _ignored = tx.send(res);
        }));
        match rx.recv_timeout(limit) {
            Ok(Ok(list)) => list,
            Ok(Err(reason)) => {
                return Err(EgressError::DnsResolutionFailed { host, reason });
            }
            Err(_timeout_err) => {
                return Err(EgressError::DnsResolutionFailed {
                    host,
                    reason: format!("DNS resolution timed out after {}ms", limit.as_millis()),
                });
            }
        }
    } else {
        (host.as_str(), port)
            .to_socket_addrs()
            .map_err(|e| EgressError::DnsResolutionFailed {
                host: host.clone(),
                reason: e.to_string(),
            })?
            .collect()
    };
    if addrs.is_empty() {
        return Err(EgressError::DnsResolutionFailed {
            host,
            reason: "DNS returned zero addresses".into(),
        });
    }
    for sa in &addrs {
        if is_non_public_ip(sa.ip()) {
            return Err(EgressError::NonPublicResolvedIp {
                host,
                ip: sa.ip(),
            });
        }
    }
    Ok(PinnedHost { host, port, addrs })
}

/// Validates a public `https://` URL (no userinfo, no fragments, no raw/internal hosts, optional
/// allowlist) and resolves + pins its public [`SocketAddr`] targets via DNS.
pub fn validate_public_https_url(
    raw_url: &str,
    allow_domains: Option<&[String]>,
) -> Result<PinnedUrl, EgressError> {
    validate_public_https_url_inner(raw_url, allow_domains, None)
}

/// Variant of [`validate_public_https_url`] bounding DNS lookup wait time to `timeout`.
pub fn validate_public_https_url_with_timeout(
    raw_url: &str,
    allow_domains: Option<&[String]>,
    timeout: Duration,
) -> Result<PinnedUrl, EgressError> {
    validate_public_https_url_inner(raw_url, allow_domains, Some(timeout))
}

fn validate_public_https_url_inner(
    raw_url: &str,
    allow_domains: Option<&[String]>,
    timeout: Option<Duration>,
) -> Result<PinnedUrl, EgressError> {
    let trimmed = raw_url.trim();
    if trimmed
        .bytes()
        .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
    {
        return Err(EgressError::MalformedHost {
            reason: "URL contains whitespace or control characters".into(),
        });
    }
    let Some(colon_idx) = trimmed.find("://") else {
        return Err(EgressError::InvalidScheme {
            scheme: "<missing>".into(),
        });
    };
    let scheme = trimmed.get(..colon_idx).unwrap_or_default();
    if !scheme.eq_ignore_ascii_case("https") {
        return Err(EgressError::InvalidScheme {
            scheme: scheme.to_string(),
        });
    }
    let rest = trimmed.get(colon_idx + 3..).unwrap_or_default();
    if rest.contains('#') {
        return Err(EgressError::FragmentForbidden);
    }
    let authority_end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = rest.get(..authority_end).unwrap_or_default();
    if authority.is_empty() {
        return Err(EgressError::MalformedHost {
            reason: "missing URL authority".into(),
        });
    }
    if authority.contains('@') {
        return Err(EgressError::UserInfoForbidden);
    }
    if authority.contains('\\') {
        return Err(EgressError::MalformedHost {
            reason: "backslash forbidden in URL authority".into(),
        });
    }
    let (raw_host, port) = if let Some(pos) = authority.rfind(':') {
        let host_part = authority.get(..pos).unwrap_or_default();
        let port_part = authority.get(pos + 1..).unwrap_or_default();
        if host_part.contains(':') || host_part.starts_with('[') {
            return Err(EgressError::RawIpBlocked {
                host: authority.to_string(),
            });
        }
        let parsed_port = port_part
            .parse::<u16>()
            .map_err(|_parse_err| EgressError::MalformedHost {
                reason: format!("invalid port `{port_part}`"),
            })?;
        (host_part, parsed_port)
    } else {
        (authority, 443u16)
    };

    let pinned = resolve_and_pin_host_inner(raw_host, port, allow_domains, timeout)?;
    Ok(PinnedUrl {
        url: trimmed.to_string(),
        host: pinned.host,
        port: pinned.port,
        addrs: pinned.addrs,
    })
}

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

fn percent_encode(input: &str, uppercase: bool) -> String {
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

fn json_escape(input: &str) -> String {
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

/// Returns `true` if `haystack` contains any secret (`len >= 4`) in raw, standard/URL base64
/// (padded, unpadded, or offset-shifted), RFC 3986 percent-encoded, or JSON-escaped form.
pub fn detect_secret_exfil(haystack: &[u8], secrets: &[&str]) -> bool {
    const B64_STD: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    const B64_URL: &[u8; 64] =
        b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

    if haystack.is_empty() || secrets.is_empty() {
        return false;
    }
    let text = String::from_utf8_lossy(haystack);

    for raw in secrets {
        let trimmed = raw.trim();
        if trimmed.len() < 4 {
            continue;
        }
        if text.contains(trimmed) {
            return true;
        }
        let bytes = trimmed.as_bytes();
        let candidates = [
            encode_base64_table(bytes, B64_STD, true),
            encode_base64_table(bytes, B64_STD, false),
            encode_base64_table(bytes, B64_URL, true),
            encode_base64_table(bytes, B64_URL, false),
            percent_encode(trimmed, true),
            percent_encode(trimmed, false),
            json_escape(trimmed),
        ];
        if candidates
            .iter()
            .any(|cand| cand.len() >= 4 && text.contains(cand.as_str()))
        {
            return true;
        }
        if bytes.len() >= 6 && bytes.len() % 3 != 0 {
            let aligned_len = bytes.len() - (bytes.len() % 3);
            if let Some(prefix) = bytes.get(..aligned_len) {
                for table in [B64_STD, B64_URL] {
                    let enc = encode_base64_table(prefix, table, false);
                    if enc.len() >= 8 && text.contains(enc.as_str()) {
                        return true;
                    }
                }
            }
        }
        if bytes.len() >= 9 {
            for prefix_len in [1usize, 2usize] {
                let mut shifted = vec![0u8; prefix_len];
                shifted.extend_from_slice(bytes);
                for table in [B64_STD, B64_URL] {
                    let full = encode_base64_table(&shifted, table, false);
                    if let Some(inner) = full.get(4..full.len().saturating_sub(2)) {
                        if inner.len() >= 8 && text.contains(inner) {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocks_private_imds_cgnat_mapped_and_nat64_ips() {
        for bad in [
            "0.0.0.0",
            "10.0.0.1",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.168.1.1",
            "192.0.2.1",
            "198.18.0.1",
            "224.0.0.1",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::169.254.169.254",
            "64:ff9b:1::1",
            "2001:db8::1",
            "3fff::1",
            "5f00::1",
            "::ffff:0:127.0.0.1",
            "2001:10::1",
            "2002:7f00:0001::1",
            "192.31.196.1",
            "192.52.193.1",
        ] {
            let ip: IpAddr = bad.parse().unwrap_or_else(|e| panic!("parse {bad}: {e}"));
            assert!(is_non_public_ip(ip), "expected non-public: {bad}");
            assert!(!is_public_routable_ip(ip));
        }

        for good in ["1.1.1.1", "8.8.8.8", "140.82.112.4", "2606:4700:4700::1111"] {
            let ip: IpAddr = good.parse().unwrap_or_else(|e| panic!("parse {good}: {e}"));
            assert!(is_public_routable_ip(ip), "expected public: {good}");
        }
    }

    #[test]
    fn host_validation_blocks_obfuscated_ips_homographs_and_internal_suffixes() {
        assert_eq!(
            normalize_and_validate_host("API.GitHub.COM.").ok().as_deref(),
            Some("api.github.com")
        );
        for bad in [
            "localhost",
            "sub.localhost",
            "printer.local",
            "metadata.google.internal",
            "db.svc",
            "intranet",
            "127.0.0.1",
            "0177.0.0.1",
            "0x7f000001",
            "2130706433",
            "127.1",
            "g\u{043e}ogle.com",
            "api.github.com@evil.com",
            "api.github.com%2f127.0.0.1",
        ] {
            assert!(
                normalize_and_validate_host(bad).is_err(),
                "expected rejection for `{bad}`"
            );
        }
    }

    #[test]
    fn wildcard_allowlist_is_fail_closed_and_boundary_exact() {
        let allowed = vec!["api.github.com".to_string(), "*.slack.com".to_string()];
        assert!(domain_matches_allowlist("api.github.com", &allowed));
        assert!(domain_matches_allowlist("hooks.slack.com", &allowed));
        assert!(domain_matches_allowlist("a.b.slack.com", &allowed));
        assert!(!domain_matches_allowlist("slack.com", &allowed));
        assert!(!domain_matches_allowlist("evilslack.com", &allowed));
        assert!(!domain_matches_allowlist("api.github.com", &[]));
    }

    #[test]
    fn url_validation_rejects_http_userinfo_fragments_and_raw_ip() {
        assert!(matches!(
            validate_public_https_url("http://api.github.com/repos", None),
            Err(EgressError::InvalidScheme { .. })
        ));
        assert!(matches!(
            validate_public_https_url("https://user:pass@api.github.com/", None),
            Err(EgressError::UserInfoForbidden)
        ));
        assert!(matches!(
            validate_public_https_url("https://api.github.com/path#frag", None),
            Err(EgressError::FragmentForbidden)
        ));
        assert!(matches!(
            validate_public_https_url("https://169.254.169.254/latest/meta-data", None),
            Err(EgressError::RawIpBlocked { .. })
        ));
        assert!(matches!(
            validate_public_https_url("https://[::1]:443/secret", None),
            Err(EgressError::RawIpBlocked { .. })
        ));
    }

    #[test]
    fn detects_raw_base64_percent_and_json_secret_exfiltration() {
        let secret = "ghp_secret+val/99=ok";
        assert!(detect_secret_exfil(
            b"Authorization: Bearer ghp_secret+val/99=ok",
            &[secret]
        ));
        assert!(detect_secret_exfil(
            b"payload=Z2hwX3NlY3JldCt2YWwvOTk9b2s=",
            &[secret]
        ));
        assert!(detect_secret_exfil(
            b"q=ghp_secret%2Bval%2F99%3Dok",
            &[secret]
        ));
        assert!(!detect_secret_exfil(
            b"completely benign telemetry event",
            &[secret]
        ));
        // 40-byte token followed by `:x-oauth-basic` in Basic auth base64!
        let ghp = "ghp_0123456789abcdef0123456789abcdef0123";
        let basic = encode_base64_table(
            format!("{ghp}:x-oauth-basic").as_bytes(),
            b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/",
            true,
        );
        assert!(detect_secret_exfil(format!("Basic {basic}").as_bytes(), &[ghp]));
    }
}
