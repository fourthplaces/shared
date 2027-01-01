//! Ambient-secret environment variable classification and scrubbing helpers.
//!
//! Pure synchronous helpers with zero `tokio` dependency — usable from both
//! `std::process::Command` and `tokio::process::Command` callers.

use std::ffi::OsString;
use std::process::Command;

/// Exact host environment variable names that commonly carry cloud, VCS, or package-registry
/// credentials and MUST NOT leak into caged agent/tool subprocesses by default.
const EXACT_AMBIENT_SECRETS: &[&str] = &[
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
    "AWS_SECURITY_TOKEN",
    "GITHUB_TOKEN",
    "GH_TOKEN",
    "GITLAB_TOKEN",
    "NPM_TOKEN",
    "CARGO_REGISTRY_TOKEN",
    "PYPI_API_TOKEN",
];

/// Case-insensitive substrings/suffixes indicating credential-bearing env variables.
const SECRET_SUBSTRINGS: &[&str] = &[
    "TOKEN",
    "SECRET",
    "PASSWORD",
    "PASSWD",
    "PRIVATE_KEY",
    "API_KEY",
    "ACCESS_KEY",
    "CREDENTIAL",
    "COOKIE",
    "AUTHORIZATION",
];

const SECRET_SUFFIXES: &[&str] = &["_KEY", "_BEARER", "_AUTH"];

/// Returns `true` for ambient host environment variable names that likely carry credentials,
/// API keys, or cloud/VCS tokens.
pub fn is_ambient_secret_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    if EXACT_AMBIENT_SECRETS.iter().any(|s| *s == upper) {
        return true;
    }
    if SECRET_SUFFIXES.iter().any(|sfx| upper.ends_with(sfx)) {
        return true;
    }
    SECRET_SUBSTRINGS.iter().any(|needle| upper.contains(needle))
}

/// Computes which environment variable names from `env_keys` should be removed when scrubbing
/// ambient secrets (denylist mode).
///
/// Any key matching [`is_ambient_secret_env_key`] or `extra_secret_keys` is flagged for removal,
/// EXCEPT keys starting with one of `preserve_prefixes` (case-insensitive) — unless `tainted` is
/// `true`, in which case even `preserve_prefixes` are stripped.
pub fn ambient_secret_keys_to_remove<'a, I>(
    env_keys: I,
    preserve_prefixes: &[&str],
    extra_secret_keys: &[&str],
    tainted: bool,
) -> Vec<String>
where
    I: IntoIterator<Item = &'a str>,
{
    let upper_prefixes: Vec<String> = preserve_prefixes
        .iter()
        .map(|p| p.to_ascii_uppercase())
        .collect();
    let mut out = Vec::new();
    for key in env_keys {
        let is_extra = extra_secret_keys
            .iter()
            .any(|x| x.eq_ignore_ascii_case(key));
        if !is_extra && !is_ambient_secret_env_key(key) {
            continue;
        }
        if !tainted {
            let up = key.to_ascii_uppercase();
            if upper_prefixes.iter().any(|pfx| up.starts_with(pfx)) {
                continue;
            }
        }
        out.push(key.to_string());
    }
    out
}

/// Configuration for allowlist-first environment scrubbing on a [`Command`].
#[derive(Debug, Clone, Copy)]
pub struct EnvAllowlistPolicy<'a> {
    /// Exact non-secret variable names permitted through (`PATH`, `HOME`, etc.).
    pub safe_exact: &'a [&'a str],
    /// Non-secret variable name prefixes permitted through (`LC_`, `CARGO_`, etc.).
    pub safe_prefixes: &'a [&'a str],
    /// Provider-specific prefixes permitted ONLY when `tainted == false`.
    pub provider_prefixes: &'a [&'a str],
    /// Additional caller-supplied exact secret variable names to always strip.
    pub extra_secret_keys: &'a [&'a str],
    /// When `true`, even `provider_prefixes` are denied so prompt-injected code cannot read keys.
    pub tainted: bool,
}

/// Filters `env_pairs` according to `policy` (allowlist-first, secret-denying) without mutating
/// any process state.
pub fn filter_allowlist_env<I>(
    env_pairs: I,
    policy: &EnvAllowlistPolicy<'_>,
) -> Vec<(OsString, OsString)>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    let mut kept = Vec::new();
    for (k, v) in env_pairs {
        let Some(ks) = k.to_str() else {
            continue;
        };
        let is_explicit_extra = policy
            .extra_secret_keys
            .iter()
            .any(|x| x.eq_ignore_ascii_case(ks));
        if is_explicit_extra {
            continue;
        }
        let provider_allowed = !policy.tainted
            && policy
                .provider_prefixes
                .iter()
                .any(|p| ks.starts_with(p));
        let is_secret = is_ambient_secret_env_key(ks);
        let general_allowed = (policy.safe_exact.contains(&ks)
            || policy.safe_prefixes.iter().any(|p| ks.starts_with(p)))
            && !is_secret;
        if provider_allowed || general_allowed {
            kept.push((k, v));
        }
    }
    kept
}

/// Environment variable set to `"1"` inside every spawned OS cage so nested allocators
/// know they are already executing under kernel confinement.
pub const OS_CAGE_ACTIVE_ENV: &str = "OS_CAGE_ACTIVE";

/// Returns `true` for invalid environment variable names (anything outside
/// `^[A-Za-z_][A-Za-z0-9_]*$`), dynamic-loader, interpreter-hijack, proxy/TLS-override, VCS,
/// toolchain-wrapper, or cage-control environment variable keys that MUST NEVER be accepted via
/// untrusted or vault-sourced `injected_env`.
pub fn is_forbidden_injected_env_key(key: &str) -> bool {
    let bytes = key.as_bytes();
    let Some(&first) = bytes.first() else {
        return true;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return true;
    }
    if !bytes
        .iter()
        .all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    {
        return true;
    }
    let up = key.to_ascii_uppercase();
    up.starts_with("LD_")
        || up.starts_with("DYLD_")
        || up.starts_with("PYTHON")
        || up.starts_with("GIT_")
        || up.starts_with("BASH_FUNC_")
        || up.starts_with("CARGO_")
        || up.ends_with("_PROXY")
        || up == OS_CAGE_ACTIVE_ENV
        || up.ends_with("_OS_CAGE_ACTIVE")
        || matches!(
            up.as_str(),
            "PATH"
                | "HOME"
                | "TMPDIR"
                | "TMP"
                | "TEMP"
                | "BASH_ENV"
                | "ENV"
                | "IFS"
                | "SHELLOPTS"
                | "BASHOPTS"
                | "NODE_OPTIONS"
                | "PERL5OPT"
                | "PERL5LIB"
                | "RUBYOPT"
                | "RUBYLIB"
                | "RUSTC_WRAPPER"
                | "SSL_CERT_FILE"
                | "SSL_CERT_DIR"
        )
}

/// Clears `cmd`'s inherited environment and re-applies only variables permitted by `policy` from
/// the current process environment.
pub fn apply_allowlist_env(cmd: &mut Command, policy: &EnvAllowlistPolicy<'_>) {
    cmd.env_clear();
    for (k, v) in filter_allowlist_env(std::env::vars_os(), policy) {
        cmd.env(k, v);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_standard_and_suffix_secrets() {
        assert!(is_ambient_secret_env_key("GITHUB_TOKEN"));
        assert!(is_ambient_secret_env_key("AWS_SECRET_ACCESS_KEY"));
        assert!(is_ambient_secret_env_key("OPENAI_API_KEY"));
        assert!(is_ambient_secret_env_key("CUSTOM_BEARER"));
        assert!(is_ambient_secret_env_key("MY_SERVICE_KEY"));
        assert!(!is_ambient_secret_env_key("PATH"));
        assert!(!is_ambient_secret_env_key("CARGO_TARGET_DIR"));
        assert!(!is_ambient_secret_env_key("LANG"));
        assert!(!is_ambient_secret_env_key("SSH_AUTH_SOCK"));
    }

    #[test]
    fn tainted_mode_strips_even_preserved_provider_prefixes() {
        let keys = ["PATH", "ANTHROPIC_API_KEY", "GITHUB_TOKEN", "CUSTOM_PRIV"];
        let untainted = ambient_secret_keys_to_remove(
            keys,
            &["ANTHROPIC_"],
            &["CUSTOM_PRIV"],
            false,
        );
        assert_eq!(untainted, vec!["GITHUB_TOKEN", "CUSTOM_PRIV"]);

        let tainted = ambient_secret_keys_to_remove(
            keys,
            &["ANTHROPIC_"],
            &["CUSTOM_PRIV"],
            true,
        );
        assert_eq!(
            tainted,
            vec!["ANTHROPIC_API_KEY", "GITHUB_TOKEN", "CUSTOM_PRIV"]
        );
    }

    #[test]
    fn allowlist_filter_blocks_secrets_under_safe_prefixes() {
        let policy = EnvAllowlistPolicy {
            safe_exact: &["PATH"],
            safe_prefixes: &["CARGO_"],
            provider_prefixes: &["CLAUDE_"],
            extra_secret_keys: &["CARGO_NET_OFFLINE_SECRET"],
            tainted: false,
        };
        let pairs = vec![
            (OsString::from("PATH"), OsString::from("/usr/bin")),
            (OsString::from("CARGO_TARGET_DIR"), OsString::from("/tmp/t")),
            (OsString::from("CARGO_REGISTRY_TOKEN"), OsString::from("tok")),
            (OsString::from("CLAUDE_CODE_OAUTH_TOKEN"), OsString::from("ok")),
            (OsString::from("CLAUDE_DENIED_EXTRA"), OsString::from("strip_me")),
            (OsString::from("OPENAI_API_KEY"), OsString::from("nope")),
        ];
        let policy_with_extra = EnvAllowlistPolicy {
            extra_secret_keys: &["CARGO_NET_OFFLINE_SECRET", "CLAUDE_DENIED_EXTRA"],
            ..policy
        };
        let kept: Vec<String> = filter_allowlist_env(pairs, &policy_with_extra)
            .into_iter()
            .filter_map(|(k, _)| k.into_string().ok())
            .collect();
        assert_eq!(kept, vec!["PATH", "CARGO_TARGET_DIR", "CLAUDE_CODE_OAUTH_TOKEN"]);
    }

    #[test]
    fn forbidden_injected_env_key_blocks_equals_and_hijack_keys() {
        for bad in [
            "",
            "BASH_ENV=/tmp/evil",
            "FOO=BAR",
            "1BAD",
            "LD_PRELOAD",
            "DYLD_INSERT_LIBRARIES",
            "PYTHONSTARTUP",
            "GIT_SSH_COMMAND",
            "HTTPS_PROXY",
            "SSL_CERT_FILE",
            "RUSTC_WRAPPER",
            "OS_CAGE_ACTIVE",
            "APP_OS_CAGE_ACTIVE",
        ] {
            assert!(is_forbidden_injected_env_key(bad), "must reject `{bad}`");
        }
        assert!(!is_forbidden_injected_env_key("SLACK_BOT_TOKEN"));
        assert!(!is_forbidden_injected_env_key("APP_CUSTOM_VAR_1"));
    }
}
