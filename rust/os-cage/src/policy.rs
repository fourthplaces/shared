//! Generic, domain-blind OS-kernel subprocess confinement policy (`SubprocessPolicy`),
//! macOS Seatbelt SBPL / Linux `bwrap` empty-root builders, and bounded one-shot execution.
//!
//! Strictly zero external dependencies and zero `unsafe`: product-specific profile inference,
//! receipt rings, and secret-regex vocabularies are injected by callers as plain data.

use crate::env::{
    apply_allowlist_env, is_forbidden_injected_env_key, EnvAllowlistPolicy, OS_CAGE_ACTIVE_ENV,
};
use crate::process::{configure_std_process_group, terminate_process_group};
use crate::scrub::{build_secret_needles, scrub_secrets_multi_encoding};
use crate::tmpdir::allocate_private_cage_tmpdir;
use std::collections::BTreeSet;
use std::fmt::Write as _;

macro_rules! sbpl {
    ($dst:expr, $($arg:tt)*) => {{
        let _ignored: bool = writeln!($dst, $($arg)*).is_err();
    }};
}
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

/// Explicit network confinement level for a caged subprocess.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkPolicy {
    /// Kernel-enforced default-deny network (except an explicit `daemon_socket` unix socket).
    Denied,
    /// Loopback TCP egress restricted strictly to one localhost port (macOS Seatbelt only;
    /// fails closed on Linux until a dedicated net-bridge is wired).
    LoopbackOnly { port: u16 },
    /// Unconfined host network (used until an egress proxy pins outbound domains).
    UnconfinedHost,
}

/// Domain-blind specification for spawning a single OS-caged subprocess.
#[derive(Debug, Clone)]
pub struct SubprocessPolicy {
    pub bin: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub network: NetworkPolicy,
    /// When `true` alongside [`NetworkPolicy::UnconfinedHost`], permits binding/accepting on
    /// `localhost:*` (e.g., local preview servers).
    pub allow_localhost_bind: bool,
    /// Explicit single unix-domain socket path carved out AFTER denying `deny_read_paths`.
    pub daemon_socket: Option<PathBuf>,
    /// Optional localhost TCP port carved out for daemon HTTP callbacks.
    pub daemon_loopback_port: Option<u16>,
    /// Narrow directories mounted read-write inside the cage.
    pub writable_dirs: Vec<PathBuf>,
    /// Narrow directories mounted read-only inside the cage.
    pub readonly_dirs: Vec<PathBuf>,
    /// Exact individual files mounted read-only (e.g., an immutable approved script snapshot).
    pub readonly_files: Vec<PathBuf>,
    /// Explicit directories/paths kernel-denied for both read and write (e.g., control-plane dirs).
    pub deny_read_paths: Vec<PathBuf>,
    /// `.git` directories whose administrative control files (`hooks`, `config`, `commondir`,
    /// `gitdir`, `modules/*/{hooks,config}`) and `.git` itself remain write/rename-locked.
    pub protect_git_dirs: Vec<PathBuf>,
    /// Optional host `$HOME`-relative subpaths to expose read-only (e.g., `.config/gh`).
    pub extra_ro_home_subpaths: Vec<String>,
    /// Optional host `$HOME`-relative single files to expose read-only (e.g., `.gitconfig`).
    pub extra_ro_home_files: Vec<String>,
    /// Additional macOS Mach service global names to allow beyond the minimal baseline.
    pub extra_mach_services: Vec<String>,
    /// Additional host directories under `$HOME` to kernel-deny (e.g., `.control-plane`).
    pub deny_home_subpaths: Vec<String>,
    /// Allow access to `tailscaled` runtime socket paths when needed.
    pub allow_tailscale_socket: bool,
    /// Seatbelt regexes denied on `file-read-data` in the final protective phase.
    pub secret_deny_regexes: Vec<String>,
    /// Seatbelt regexes exempted from `secret_deny_regexes` (e.g., `.env.example`).
    pub secret_allow_regexes: Vec<String>,
    /// Additional exact secret filenames/patterns denied on `file-read-data` and `file-write*`
    /// (case-insensitive regexes on macOS, exact lowercased filenames on Linux).
    pub control_plane_deny_regexes: Vec<String>,
    pub control_plane_deny_filenames: Vec<String>,
    /// Explicit key/value pairs injected strictly AFTER `apply_allowlist_env`.
    pub injected_env: Vec<(String, String)>,
    /// Additional non-secret host env var names permitted through the allowlist filter.
    pub allow_env_exact: Vec<String>,
    /// Additional caller-supplied secret env var names to always strip from host env.
    pub extra_stripped_env_keys: Vec<String>,
    /// When `false` (default), `HOME` points at the disposable private tmpdir.
    pub preserve_host_home_env: bool,
    /// Optional additional marker env var set to `"1"` inside the cage (in addition to `OS_CAGE_ACTIVE`).
    pub cage_marker_env: Option<String>,
    /// Short human-readable label for comments and diagnostics.
    pub label: String,
}

/// Metadata captured directly from the rendered OS confinement policy (single source of truth).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderedCageMeta {
    pub backend: &'static str,
    pub rendered_policy: String,
    pub egress_confined: bool,
    /// `true` when every configured secret-file rule is enforced without budget exhaustion
    /// (always `true` on macOS regex rules; reflects scan completeness on Linux `bwrap`).
    pub secret_scan_complete: bool,
}

/// RAII handle wrapping a prepared OS-caged [`Command`] and its disposable private temp dir.
pub struct CagedSpawn {
    pub cmd: Command,
    cleanup_dir: Option<PathBuf>,
    pub meta: RenderedCageMeta,
}

impl CagedSpawn {
    /// Constructs a [`CagedSpawn`] from prepared parts (useful when an outer adapter wraps
    /// [`CagedSpawn`] and delegates bounded execution back to [`run_bounded_caged`]).
    pub fn from_parts(
        cmd: Command,
        cleanup_dir: Option<PathBuf>,
        meta: RenderedCageMeta,
    ) -> Self {
        Self {
            cmd,
            cleanup_dir,
            meta,
        }
    }

    /// Transfers ownership of the private temp directory to a long-lived supervisor.
    pub fn take_cleanup_dir(&mut self) -> Option<PathBuf> {
        self.cleanup_dir.take()
    }

    /// Consumes this [`CagedSpawn`] and returns `(cmd, cleanup_dir, meta)` without deleting
    /// `cleanup_dir` on drop (the caller assumes ownership of `cleanup_dir`).
    pub fn into_parts(mut self) -> (Command, Option<PathBuf>, RenderedCageMeta) {
        let cmd = std::mem::replace(&mut self.cmd, Command::new(""));
        let cleanup_dir = self.cleanup_dir.take();
        let meta = self.meta.clone();
        (cmd, cleanup_dir, meta)
    }
}

impl Drop for CagedSpawn {
    fn drop(&mut self) {
        if let Some(dir) = self.cleanup_dir.take() {
            let _ignored = fs::remove_dir_all(&dir);
        }
    }
}

/// Result of running a bounded one-shot caged subprocess.
#[derive(Debug, Clone)]
pub struct BoundedOutput {
    pub status: ExitStatus,
    pub stdout: String,
    pub stderr: String,
    pub stdout_truncated: bool,
    pub stderr_truncated: bool,
}

/// Error returned by [`run_bounded_caged`].
#[derive(Debug)]
pub enum BoundedRunError {
    Spawn(io::Error),
    Timeout { timeout_secs: u64 },
    Io(io::Error),
}

impl std::fmt::Display for BoundedRunError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Spawn(e) => write!(f, "failed to launch caged subprocess: {e}"),
            Self::Timeout { timeout_secs } => {
                write!(f, "caged subprocess timed out after {timeout_secs}s")
            }
            Self::Io(e) => write!(f, "caged subprocess I/O failure: {e}"),
        }
    }
}

impl std::error::Error for BoundedRunError {}

/// Canonicalizes `p`, or canonicalizes its deepest existing ancestor and appends remaining segments.
pub fn canon_best_effort(p: &Path) -> PathBuf {
    if let Ok(c) = fs::canonicalize(p) {
        return c;
    }
    let mut missing: Vec<std::ffi::OsString> = Vec::new();
    let mut cur = p;
    while let Some(parent) = cur.parent() {
        if let Some(name) = cur.file_name() {
            missing.push(name.to_os_string());
        }
        if let Ok(mut canon_parent) = fs::canonicalize(parent) {
            for comp in missing.into_iter().rev() {
                canon_parent.push(comp);
            }
            return canon_parent;
        }
        cur = parent;
    }
    p.to_path_buf()
}

/// Verifies that `path` contains NO symlink components below `root` and canonicalizes strictly
/// inside `root`. Fails closed on any symlink traversal or escape.
pub fn verify_symlink_free_descendant(root: &Path, path: &Path) -> io::Result<PathBuf> {
    let canon_root = fs::canonicalize(root)?;
    let rel = if path.is_absolute() {
        path.strip_prefix(root)
            .or_else(|_err| path.strip_prefix(&canon_root))
            .map_err(|_strip_err| {
                io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "path `{}` escapes containment root `{}`",
                        path.display(),
                        root.display()
                    ),
                )
            })?
    } else {
        path
    };
    let mut cur = canon_root.clone();
    for comp in rel.components() {
        match comp {
            std::path::Component::Normal(seg) => {
                cur.push(seg);
                if let Ok(meta) = fs::symlink_metadata(&cur) {
                    if meta.file_type().is_symlink() {
                        return Err(io::Error::new(
                            io::ErrorKind::PermissionDenied,
                            format!(
                                "refusing symlink component `{}` inside `{}`",
                                cur.display(),
                                canon_root.display()
                            ),
                        ));
                    }
                }
            }
            std::path::Component::CurDir => {}
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing traversal component in `{}`", path.display()),
                ));
            }
        }
    }
    let canon_final = canon_best_effort(&cur);
    if !canon_final.starts_with(&canon_root) {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "resolved path `{}` escapes containment root `{}`",
                canon_final.display(),
                canon_root.display()
            ),
        ));
    }
    Ok(canon_final)
}

/// Default host `$HOME`-relative credential subdirectories kernel-denied by `os-cage`.
const DEFAULT_DENIED_HOME_CREDS: &[&str] = &[
    ".aws",
    ".gnupg",
    ".kube",
    ".docker",
    ".netrc",
    "Library/Keychains",
    "Library/LaunchAgents",
    ".ssh",
];

fn validate_relative_home_subpath(kind: &str, rel: &str) -> io::Result<()> {
    let p = Path::new(rel);
    if rel.trim().is_empty() || p.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("refusing empty or absolute `{kind}` `{rel}` in os-cage"),
        ));
    }
    for comp in p.components() {
        if !matches!(comp, std::path::Component::Normal(_)) {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing non-normal path component in `{kind}` `{rel}`"),
            ));
        }
    }
    Ok(())
}

/// Validates that no granted `readonly_dirs`, `writable_dirs`, `readonly_files`, or
/// `extra_ro_home_*` is a symlink, escapes via `..`, equals `/`, equals ANY `deny_read_paths`
/// entry, or equals/covers `$HOME` or any `deny_home_subpaths`.
pub fn validate_policy_grants(
    policy: &SubprocessPolicy,
    home_dir: Option<&Path>,
) -> io::Result<()> {
    for rel in &policy.extra_ro_home_subpaths {
        validate_relative_home_subpath("extra_ro_home_subpaths", rel)?;
    }
    for rel in &policy.extra_ro_home_files {
        validate_relative_home_subpath("extra_ro_home_files", rel)?;
    }
    for rel in &policy.deny_home_subpaths {
        validate_relative_home_subpath("deny_home_subpaths", rel)?;
    }
    for rx in policy
        .secret_deny_regexes
        .iter()
        .chain(policy.secret_allow_regexes.iter())
        .chain(policy.control_plane_deny_regexes.iter())
    {
        if rx.contains('"') || rx.chars().any(char::is_control) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "refusing Seatbelt regex containing quote or control character",
            ));
        }
    }

    let denied_canon: Vec<PathBuf> = policy
        .deny_read_paths
        .iter()
        .map(|p| canon_best_effort(p))
        .collect();
    let mut home_roots: Vec<PathBuf> = Vec::new();
    if let Some(h) = home_dir {
        let ch = canon_best_effort(h);
        for rel in &policy.deny_home_subpaths {
            home_roots.push(ch.join(rel));
        }
        home_roots.push(ch);
    }

    for (kind, dir) in policy
        .writable_dirs
        .iter()
        .map(|d| ("writable_dir", d))
        .chain(policy.readonly_dirs.iter().map(|d| ("readonly_dir", d)))
        .chain(policy.readonly_files.iter().map(|d| ("readonly_file", d)))
    {
        if let Ok(meta) = fs::symlink_metadata(dir) {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!("refusing symlink `{kind}` `{}` in os-cage", dir.display()),
                ));
            }
        }
        let cd = canon_best_effort(dir);
        if cd == Path::new("/") {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("refusing root `/` as `{kind}` in os-cage"),
            ));
        }
        for prot in &home_roots {
            if cd == *prot || prot.starts_with(&cd) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing `{kind}` `{}` that covers protected root `{}`",
                        cd.display(),
                        prot.display()
                    ),
                ));
            }
        }
        for denied in &denied_canon {
            if cd == *denied {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    format!(
                        "refusing `{kind}` `{}` equal to denied path `{}`",
                        cd.display(),
                        denied.display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

fn sanitize_sbpl_comment(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(120)
        .collect()
}

fn push_sbpl_path_variants(out: &mut String, kind: &str, path: &Path) {
    let canon = canon_best_effort(path);
    sbpl!(
        out,
        "  ({kind} \"{}\")",
        crate::seatbelt::escape_sbpl_path(&canon)
    );
    if canon != path {
        sbpl!(
            out,
            "  ({kind} \"{}\")",
            crate::seatbelt::escape_sbpl_path(path)
        );
    }
}

fn collect_ancestor_dirs(paths: &[PathBuf]) -> Vec<PathBuf> {
    let mut set = BTreeSet::new();
    for p in paths {
        for variant in [canon_best_effort(p), p.clone()] {
            let mut cur = variant.as_path();
            while let Some(parent) = cur.parent() {
                if !parent.as_os_str().is_empty() {
                    set.insert(parent.to_path_buf());
                }
                cur = parent;
            }
        }
    }
    set.into_iter().collect()
}

/// Pure, deterministic macOS Seatbelt (SBPL) policy builder for [`SubprocessPolicy`].
pub fn build_seatbelt_profile(
    policy: &SubprocessPolicy,
    private_tmp: &Path,
    home_dir: Option<&Path>,
) -> String {
    let canon_tmp = canon_best_effort(private_tmp);
    let canon_home = home_dir.map(canon_best_effort);
    let canon_bin = canon_best_effort(Path::new(&policy.bin));

    let mut stat_targets: Vec<PathBuf> =
        vec![policy.cwd.clone(), canon_tmp.clone(), canon_bin.clone()];
    stat_targets.extend(policy.readonly_dirs.iter().cloned());
    stat_targets.extend(policy.readonly_files.iter().cloned());
    stat_targets.extend(policy.writable_dirs.iter().cloned());
    if let Some(ref sock) = policy.daemon_socket {
        stat_targets.push(sock.clone());
    }
    if let Some(ref h) = canon_home {
        for rel in &policy.extra_ro_home_subpaths {
            stat_targets.push(h.join(rel));
        }
        for rel in &policy.extra_ro_home_files {
            stat_targets.push(h.join(rel));
        }
    }
    let ancestors = collect_ancestor_dirs(&stat_targets);

    let mut out = String::with_capacity(4096);
    sbpl!(
        &mut out,
        ";; @generated by os-cage SubprocessPolicy ({})",
        sanitize_sbpl_comment(&policy.label)
    );
    sbpl!(&mut out, "(version 1)");
    sbpl!(&mut out, "(deny default)");
    sbpl!(
        &mut out,
        "(allow process-exec process-fork ipc-posix-shm-read-data)"
    );
    sbpl!(&mut out, "(allow signal (target same-sandbox))");
    sbpl!(&mut out, "(allow system-socket)");

    // Minimal sysctl-read allowlist (omits `kern.procargs*` / `kern.proc.*`).
    sbpl!(&mut out, "(allow sysctl-read");
    for pfx in [
        "hw.",
        "kern.os",
        "kern.version",
        "kern.hostname",
        "kern.argmax",
        "kern.maxproc",
        "kern.ngroups",
        "kern.clockrate",
        "kern.boottime",
        "kern.secure_kernel",
        "kern.usrstack",
        "machdep.",
        "vm.",
        "security.mac.sandbox",
    ] {
        sbpl!(&mut out, "  (sysctl-name-prefix \"{pfx}\")");
    }
    sbpl!(&mut out, ")");

    // Minimal Mach lookup allowlist (omits LaunchServices, launchd, SecurityServer/keychain, and pasteboard).
    sbpl!(&mut out, "(allow mach-lookup");
    for svc in [
        "com.apple.system.opendirectoryd.libinfo",
        "com.apple.system.opendirectoryd.membership",
        "com.apple.SystemConfiguration.configd",
        "com.apple.SystemConfiguration.DNSConfiguration",
        "com.apple.dnssd.service",
        "com.apple.trustd.agent",
        "com.apple.trustd",
        "com.apple.ocspd",
        "com.apple.system.logger",
        "com.apple.logd",
        "com.apple.system.notification_center",
        "com.apple.cfprefsd.daemon",
        "com.apple.cfprefsd.agent",
        "com.apple.distributed_notifications@Uv3",
        "com.apple.bsd.dirhelper",
    ] {
        sbpl!(&mut out, "  (global-name \"{svc}\")");
    }
    for svc in &policy.extra_mach_services {
        sbpl!(
            &mut out,
            "  (global-name \"{}\")",
            crate::seatbelt::escape_sbpl_str(svc)
        );
    }
    sbpl!(&mut out, ")");

    // Phase (b): Ancestor metadata-only stat (NO `/tmp` `readdir`).
    sbpl!(&mut out, "\n;; Phase (b): Ancestor metadata for realpath/stat");
    sbpl!(&mut out, "(allow file-read-metadata");
    for lit in [
        "/",
        "/etc",
        "/opt",
        "/private",
        "/private/var",
        "/var",
        "/tmp",
        "/private/tmp",
    ] {
        sbpl!(&mut out, "  (literal \"{lit}\")");
    }
    for anc in &ancestors {
        sbpl!(
            &mut out,
            "  (literal \"{}\")",
            crate::seatbelt::escape_sbpl_path(anc)
        );
    }
    if let Some(ref h) = canon_home {
        sbpl!(
            &mut out,
            "  (literal \"{}\")",
            crate::seatbelt::escape_sbpl_path(h)
        );
    }
    sbpl!(&mut out, ")");

    // Phase (a): OS/runtime read-only baseline + explicit narrow grants.
    sbpl!(
        &mut out,
        "\n;; Phase (a): OS/runtime read-only & explicit narrow grants"
    );
    sbpl!(&mut out, "(allow file-read*");
    sbpl!(&mut out, "  (literal \"/\")");
    for sub in [
        "/usr",
        "/bin",
        "/sbin",
        "/System",
        "/Library/Apple",
        "/Library/Frameworks",
        "/Library/Preferences",
        "/Library/Developer",
        "/Applications/Xcode.app",
        "/opt/homebrew",
        "/nix",
        "/dev",
        "/etc",
        "/private/etc",
        "/private/var/db",
        "/private/var/select",
    ] {
        sbpl!(&mut out, "  (subpath \"{sub}\")");
    }
    push_sbpl_path_variants(&mut out, "literal", &canon_bin);
    for ro in &policy.readonly_dirs {
        push_sbpl_path_variants(&mut out, "subpath", ro);
    }
    for rf in &policy.readonly_files {
        push_sbpl_path_variants(&mut out, "literal", rf);
    }
    if let Some(ref h) = canon_home {
        for rel in &policy.extra_ro_home_subpaths {
            push_sbpl_path_variants(&mut out, "subpath", &h.join(rel));
        }
        for rel in &policy.extra_ro_home_files {
            push_sbpl_path_variants(&mut out, "literal", &h.join(rel));
        }
    }
    if policy.allow_tailscale_socket {
        sbpl!(&mut out, "  (subpath \"/private/var/run/tailscale\")");
        sbpl!(&mut out, "  (subpath \"/var/run/tailscale\")");
    }
    sbpl!(&mut out, ")");

    sbpl!(
        &mut out,
        "(allow file-write* (literal \"/dev/null\") (literal \"/dev/zero\") (subpath \"/dev/fd\"))"
    );

    sbpl!(&mut out, "(allow file-read* file-write*");
    push_sbpl_path_variants(&mut out, "subpath", &canon_tmp);
    for wd in &policy.writable_dirs {
        push_sbpl_path_variants(&mut out, "subpath", wd);
    }
    sbpl!(&mut out, ")");

    match policy.network {
        NetworkPolicy::Denied => {
            sbpl!(&mut out, "\n;; NetworkPolicy::Denied");
            sbpl!(&mut out, "(deny network-outbound)");
            sbpl!(&mut out, "(deny network-inbound)");
        }
        NetworkPolicy::LoopbackOnly { port } => {
            sbpl!(&mut out, "\n;; NetworkPolicy::LoopbackOnly (port {port})");
            sbpl!(&mut out, "(deny network-outbound)");
            sbpl!(&mut out, "(deny network-inbound)");
            if port > 0 {
                sbpl!(
                    &mut out,
                    "(allow network-outbound (remote ip \"localhost:{port}\"))"
                );
            }
        }
        NetworkPolicy::UnconfinedHost => {
            sbpl!(&mut out, "\n;; NetworkPolicy::UnconfinedHost");
            sbpl!(&mut out, "(allow network-outbound)");
            if policy.allow_localhost_bind {
                sbpl!(&mut out, "(allow network-bind (local ip \"localhost:*\"))");
                sbpl!(
                    &mut out,
                    "(allow network-inbound (local ip \"localhost:*\"))"
                );
            }
        }
    }

    // Phase (c): Protective denies — seal host credential stores & `deny_read_paths`.
    sbpl!(
        &mut out,
        "\n;; Phase (c): Protective denies (control plane & host credential stores)"
    );
    sbpl!(&mut out, "(deny file-read* file-write* network-outbound");
    if let Some(ref h) = canon_home {
        for rel in &policy.deny_home_subpaths {
            push_sbpl_path_variants(&mut out, "subpath", &h.join(rel));
        }
        for cred_rel in DEFAULT_DENIED_HOME_CREDS {
            push_sbpl_path_variants(&mut out, "subpath", &h.join(cred_rel));
        }
        if !policy
            .extra_ro_home_subpaths
            .iter()
            .any(|p| p == ".config/gh")
        {
            push_sbpl_path_variants(&mut out, "subpath", &h.join(".config/gh"));
        }
    }
    for dp in &policy.deny_read_paths {
        push_sbpl_path_variants(&mut out, "subpath", dp);
    }
    if let Some(ref sock) = policy.daemon_socket {
        if let Some(fname) = sock.file_name().and_then(|s| s.to_str()) {
            let mut escaped = String::with_capacity(fname.len() + 8);
            for ch in fname.chars() {
                if ch.is_control() || ch == '"' || ch == '\\' {
                    continue;
                }
                if matches!(
                    ch,
                    '.' | '+' | '*' | '?' | '^' | '$' | '(' | ')' | '[' | ']' | '{' | '}' | '|'
                ) {
                    escaped.push('[');
                    escaped.push(ch);
                    escaped.push(']');
                } else {
                    escaped.push(ch);
                }
            }
            if !escaped.is_empty() {
                sbpl!(&mut out, "  (regex #\"{escaped}$\")");
            }
        }
    }
    sbpl!(&mut out, ")");

    // Re-allow explicit single files inside denied home dirs (e.g. `.ssh/known_hosts`).
    if let Some(ref h) = canon_home {
        if !policy.extra_ro_home_files.is_empty() {
            sbpl!(&mut out, "(allow file-read*");
            for rel in &policy.extra_ro_home_files {
                push_sbpl_path_variants(&mut out, "literal", &h.join(rel));
            }
            sbpl!(&mut out, ")");
        }
    }

    // Phase (d): Narrow surgical carve-outs strictly AFTER Phase (c) denies.
    let mut denied_canon: Vec<PathBuf> = policy
        .deny_read_paths
        .iter()
        .map(|p| canon_best_effort(p))
        .collect();
    if let Some(ref h) = canon_home {
        for rel in &policy.deny_home_subpaths {
            denied_canon.push(canon_best_effort(&h.join(rel)));
        }
    }

    let carved_readonly: Vec<&PathBuf> = policy
        .readonly_dirs
        .iter()
        .filter(|rd| {
            let cr = canon_best_effort(rd);
            denied_canon.iter().any(|d| cr != *d && cr.starts_with(d))
        })
        .collect();
    if !policy.readonly_files.is_empty() || !carved_readonly.is_empty() {
        sbpl!(
            &mut out,
            "\n;; Phase (d.1): Exact readonly_files literals & strict descendant readonly_dirs"
        );
        sbpl!(&mut out, "(allow file-read*");
        for rf in &policy.readonly_files {
            push_sbpl_path_variants(&mut out, "literal", rf);
        }
        for rd in &carved_readonly {
            push_sbpl_path_variants(&mut out, "subpath", rd);
        }
        sbpl!(&mut out, ")");
    }

    let carved_writable: Vec<&PathBuf> = policy
        .writable_dirs
        .iter()
        .filter(|wd| {
            let cw = canon_best_effort(wd);
            denied_canon.iter().any(|d| cw != *d && cw.starts_with(d))
        })
        .collect();
    if !carved_writable.is_empty() {
        sbpl!(
            &mut out,
            "\n;; Phase (d.2): Scoped writable subdirs strictly beneath denied root"
        );
        sbpl!(&mut out, "(allow file-read* file-write*");
        for wd in &carved_writable {
            push_sbpl_path_variants(&mut out, "subpath", wd);
        }
        sbpl!(&mut out, ")");
    }

    if !policy.readonly_files.is_empty()
        || !carved_readonly.is_empty()
        || !carved_writable.is_empty()
    {
        let mut carved_targets: Vec<PathBuf> = vec![policy.cwd.clone()];
        carved_targets.extend(policy.readonly_files.iter().cloned());
        carved_targets.extend(carved_readonly.iter().map(|p| (*p).clone()));
        carved_targets.extend(carved_writable.iter().map(|p| (*p).clone()));
        let carved_anc = collect_ancestor_dirs(&carved_targets);
        if !carved_anc.is_empty() {
            sbpl!(
                &mut out,
                "\n;; Phase (d.2b): Ancestor metadata-only stat for carved-out targets"
            );
            sbpl!(&mut out, "(allow file-read-metadata");
            for anc in &carved_anc {
                sbpl!(
                    &mut out,
                    "  (literal \"{}\")",
                    crate::seatbelt::escape_sbpl_path(anc)
                );
            }
            sbpl!(&mut out, ")");
        }
    }

    if let Some(ref sock) = policy.daemon_socket {
        let canon_sock = canon_best_effort(sock);
        sbpl!(
            &mut out,
            "\n;; Phase (d.3): Explicit control unix-socket carve-out"
        );
        sbpl!(&mut out, "(allow file-read-metadata");
        push_sbpl_path_variants(&mut out, "literal", &canon_sock);
        if let Some(parent) = canon_sock.parent() {
            sbpl!(
                &mut out,
                "  (literal \"{}\")",
                crate::seatbelt::escape_sbpl_path(parent)
            );
        }
        if let Some(raw_parent) = sock.parent() {
            if Some(raw_parent) != canon_sock.parent() {
                sbpl!(
                    &mut out,
                    "  (literal \"{}\")",
                    crate::seatbelt::escape_sbpl_path(raw_parent)
                );
            }
        }
        sbpl!(&mut out, ")");
        sbpl!(
            &mut out,
            "(allow network-outbound (remote unix-socket (path-literal \"{}\")))",
            crate::seatbelt::escape_sbpl_path(&canon_sock)
        );
        if canon_sock != *sock {
            sbpl!(
                &mut out,
                "(allow network-outbound (remote unix-socket (path-literal \"{}\")))",
                crate::seatbelt::escape_sbpl_path(sock)
            );
        }
    }
    if let Some(port) = policy.daemon_loopback_port.filter(|&p| p > 0) {
        sbpl!(
            &mut out,
            "(allow network-outbound (remote ip \"localhost:{port}\"))"
        );
    }

    // Phase (e): Final last-match-wins secret/control-plane fence & hardened `.git` locks.
    sbpl!(
        &mut out,
        "\n;; Phase (e): Final last-match-wins control-plane, secret, & .git locks"
    );
    if !policy.protect_git_dirs.is_empty() {
        sbpl!(&mut out, "(deny file-write*");
        for gd in &policy.protect_git_dirs {
            push_sbpl_path_variants(&mut out, "literal", gd);
            push_sbpl_path_variants(&mut out, "subpath", &gd.join("hooks"));
            push_sbpl_path_variants(&mut out, "literal", &gd.join("config"));
            push_sbpl_path_variants(&mut out, "literal", &gd.join("commondir"));
            push_sbpl_path_variants(&mut out, "literal", &gd.join("gitdir"));
        }
        sbpl!(
            &mut out,
            "  (regex #\"(^|/)[.][gG][iI][tT](/([hH][oO][oO][kK][sS]|[cC][oO][nN][fF][iI][gG]|[cC][oO][mM][mM][oO][nN][dD][iI][rR]|[gG][iI][tT][dD][iI][rR]|[mM][oO][dD][uU][lL][eE][sS]/[^/]+/([hH][oO][oO][kK][sS]|[cC][oO][nN][fF][iI][gG]))(/|$)|$)\")"
        );
        sbpl!(&mut out, ")");
    }
    if !policy.control_plane_deny_regexes.is_empty() {
        sbpl!(&mut out, "(deny file-read-data file-write*");
        for rx in &policy.control_plane_deny_regexes {
            sbpl!(&mut out, "  (regex #\"{rx}\")");
        }
        sbpl!(&mut out, ")");
    }
    if !policy.secret_deny_regexes.is_empty() {
        sbpl!(
            &mut out,
            "(deny file-read-data\n  (require-all\n    (require-any"
        );
        for rx in &policy.secret_deny_regexes {
            sbpl!(&mut out, "      (regex #\"{rx}\")");
        }
        sbpl!(&mut out, "    )");
        if !policy.secret_allow_regexes.is_empty() {
            sbpl!(&mut out, "    (require-not\n      (require-any");
            for rx in &policy.secret_allow_regexes {
                sbpl!(&mut out, "        (regex #\"{rx}\")");
            }
            sbpl!(&mut out, "      )\n    )");
        }
        sbpl!(&mut out, "  )\n)");
    }

    out
}

fn is_generic_secret_filename(lower: &str, extra_deny_names: &[String]) -> bool {
    if extra_deny_names
        .iter()
        .any(|n| n.eq_ignore_ascii_case(lower))
    {
        return true;
    }
    let is_dotenv = lower == ".env"
        || (lower.starts_with(".env.")
            && !matches!(lower, ".env.example" | ".env.sample" | ".env.template"));
    let is_ssh_priv = !lower.ends_with(".pub")
        && (lower.starts_with("id_rsa")
            || lower.starts_with("id_ed25519")
            || lower.starts_with("id_ecdsa")
            || lower.starts_with("id_dsa"));
    is_dotenv
        || is_ssh_priv
        || lower == ".netrc"
        || lower == ".git-credentials"
        || lower.ends_with(".pem")
        || lower.ends_with(".key")
        || lower.ends_with(".p12")
        || lower.ends_with(".pfx")
        || lower.ends_with(".kdbx")
}

fn collect_secret_files_recursive(
    root: &Path,
    extra_deny_names: &[String],
    depth: usize,
    budget: &mut usize,
    complete: &mut bool,
    out: &mut Vec<PathBuf>,
) {
    if depth > 12 {
        *complete = false;
        return;
    }
    if *budget == 0 {
        *complete = false;
        return;
    }
    let Ok(entries) = fs::read_dir(root) else {
        return;
    };
    for ent in entries.flatten() {
        if *budget == 0 {
            *complete = false;
            break;
        }
        *budget -= 1;
        let p = ent.path();
        let Ok(meta) = fs::symlink_metadata(&p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        let name = ent.file_name().to_string_lossy().to_string();
        let lower = name.to_ascii_lowercase();
        if meta.file_type().is_dir() {
            if matches!(name.as_str(), "target" | "node_modules" | ".git") {
                continue;
            }
            collect_secret_files_recursive(&p, extra_deny_names, depth + 1, budget, complete, out);
        } else if meta.file_type().is_file() && is_generic_secret_filename(&lower, extra_deny_names)
        {
            out.push(canon_best_effort(&p));
        }
    }
}

/// Pure, deterministic, empty-root default-deny Linux `bwrap` argv builder for [`SubprocessPolicy`].
pub fn build_bwrap_args(
    policy: &SubprocessPolicy,
    private_tmp: &Path,
    home_dir: Option<&Path>,
    pid_ns_supported: bool,
) -> Vec<String> {
    build_bwrap_args_checked(policy, private_tmp, home_dir, pid_ns_supported).0
}

fn build_bwrap_args_checked(
    policy: &SubprocessPolicy,
    private_tmp: &Path,
    home_dir: Option<&Path>,
    pid_ns_supported: bool,
) -> (Vec<String>, bool) {
    let mut args = vec![
        "--new-session".to_string(),
        "--die-with-parent".to_string(),
        "--unshare-ipc".to_string(),
        "--unshare-uts".to_string(),
        "--cap-drop".to_string(),
        "ALL".to_string(),
        "--dev".to_string(),
        "/dev".to_string(),
        "--tmpfs".to_string(),
        "/tmp".to_string(),
        "--tmpfs".to_string(),
        "/run".to_string(),
        "--tmpfs".to_string(),
        "/var/run".to_string(),
    ];

    if pid_ns_supported {
        args.push("--unshare-pid".to_string());
        args.push("--proc".to_string());
        args.push("/proc".to_string());
    } else {
        args.push("--tmpfs".to_string());
        args.push("/proc".to_string());
    }

    if matches!(policy.network, NetworkPolicy::Denied) {
        args.push("--unshare-net".to_string());
    }

    for sys_dir in [
        "/usr", "/bin", "/sbin", "/lib", "/lib64", "/lib32", "/etc", "/opt", "/nix",
    ] {
        let p = Path::new(sys_dir);
        if p.exists() {
            args.push("--ro-bind".to_string());
            args.push(sys_dir.to_string());
            args.push(sys_dir.to_string());
        }
    }

    let canon_tmp = canon_best_effort(private_tmp);
    let tmp_s = canon_tmp.to_string_lossy().to_string();
    args.push("--bind".to_string());
    args.push(tmp_s.clone());
    args.push(tmp_s);

    for ro in &policy.readonly_dirs {
        let c = canon_best_effort(ro);
        if c.exists() {
            let s = c.to_string_lossy().to_string();
            args.push("--ro-bind".to_string());
            args.push(s.clone());
            args.push(s);
        }
    }
    for wd in &policy.writable_dirs {
        let c = canon_best_effort(wd);
        if c.exists() {
            let s = c.to_string_lossy().to_string();
            args.push("--bind".to_string());
            args.push(s.clone());
            args.push(s);
        }
    }

    // Phase (c): Deny overlays AFTER general grants.
    let canon_home = home_dir.map(canon_best_effort);
    let mut masked_roots: Vec<PathBuf> = Vec::new();
    let mut forbidden_home_subtrees: Vec<PathBuf> = Vec::new();
    if let Some(ref h) = canon_home {
        let hs = h.to_string_lossy().to_string();
        args.push("--tmpfs".to_string());
        args.push(hs);
        // Include `$HOME` itself in `masked_roots` so legitimate workspaces under `$HOME`
        // (e.g. `$HOME/projects/repo`) are re-bound in Phase (d) AFTER `--tmpfs $HOME`, while
        // `forbidden_home_subtrees` guarantees credential stores stay masked!
        masked_roots.push(h.clone());
        for rel in &policy.deny_home_subpaths {
            masked_roots.push(h.join(rel));
        }
        for cred_rel in DEFAULT_DENIED_HOME_CREDS {
            forbidden_home_subtrees.push(h.join(cred_rel));
        }
        if !policy
            .extra_ro_home_subpaths
            .iter()
            .any(|p| p == ".config/gh")
        {
            forbidden_home_subtrees.push(h.join(".config/gh"));
        }
    }
    for dp in &policy.deny_read_paths {
        let cd = canon_best_effort(dp);
        if cd != Path::new("/") && cd != Path::new("/tmp") {
            let ds = cd.to_string_lossy().to_string();
            args.push("--tmpfs".to_string());
            args.push(ds);
            masked_roots.push(cd);
        }
    }

    // Phase (d): Strict-descendant carve-outs AFTER denies (never re-exposing credential dirs).
    for rf in &policy.readonly_files {
        let c = canon_best_effort(rf);
        if c.exists() {
            let s = c.to_string_lossy().to_string();
            args.push("--ro-bind".to_string());
            args.push(s.clone());
            args.push(s);
        }
    }
    let is_carve_eligible = |c: &Path| -> bool {
        masked_roots.iter().any(|d| c != d && c.starts_with(d))
            && !forbidden_home_subtrees.iter().any(|f| c.starts_with(f))
    };
    for rd in &policy.readonly_dirs {
        let c = canon_best_effort(rd);
        if c.exists() && is_carve_eligible(&c) {
            let s = c.to_string_lossy().to_string();
            args.push("--ro-bind".to_string());
            args.push(s.clone());
            args.push(s);
        }
    }
    for wd in &policy.writable_dirs {
        let c = canon_best_effort(wd);
        if c.exists() && is_carve_eligible(&c) {
            let s = c.to_string_lossy().to_string();
            args.push("--bind".to_string());
            args.push(s.clone());
            args.push(s);
        }
    }
    if let Some(ref h) = canon_home {
        for rel in policy
            .extra_ro_home_subpaths
            .iter()
            .chain(policy.extra_ro_home_files.iter())
        {
            let p = h.join(rel);
            if p.exists() {
                let s = p.to_string_lossy().to_string();
                args.push("--ro-bind".to_string());
                args.push(s.clone());
                args.push(s);
            }
        }
    }
    if policy.allow_tailscale_socket {
        for ts_sock in [
            "/var/run/tailscale/tailscaled.sock",
            "/run/tailscale/tailscaled.sock",
        ] {
            let p = Path::new(ts_sock);
            if p.exists() {
                args.push("--bind".to_string());
                args.push(ts_sock.to_string());
                args.push(ts_sock.to_string());
            }
        }
    }
    if let Some(ref sock) = policy.daemon_socket {
        let cs = canon_best_effort(sock);
        let s = cs.to_string_lossy().to_string();
        args.push("--bind".to_string());
        args.push(s.clone());
        args.push(s);
    }

    // Phase (e): `.git` administrative control-path read-only bind-mounts (un-renameable EBUSY
    // mountpoints that still allow `.git/index.lock` and `.git/HEAD.lock` for normal `git add`/
    // `git commit`!) & recursive non-symlink secret overlays.
    for gd in &policy.protect_git_dirs {
        let cgd = canon_best_effort(gd);
        if cgd.is_dir() {
            for control_sub in ["hooks", "config", "commondir", "gitdir"] {
                let target = cgd.join(control_sub);
                if target.exists() {
                    let s = target.to_string_lossy().to_string();
                    args.push("--ro-bind".to_string());
                    args.push(s.clone());
                    args.push(s);
                }
            }
            let modules_dir = cgd.join("modules");
            if let Ok(entries) = fs::read_dir(&modules_dir) {
                for ent in entries.flatten() {
                    let mod_path = ent.path();
                    if mod_path.is_dir() {
                        for control_sub in ["hooks", "config"] {
                            let target = mod_path.join(control_sub);
                            if target.exists() {
                                let s = target.to_string_lossy().to_string();
                                args.push("--ro-bind".to_string());
                                args.push(s.clone());
                                args.push(s);
                            }
                        }
                    }
                }
            }
        }
    }
    let mut secret_files = Vec::new();
    let mut scan_budget = 32_768usize;
    let mut scan_complete = true;
    for dir in policy.readonly_dirs.iter().chain(policy.writable_dirs.iter()) {
        let c = canon_best_effort(dir);
        collect_secret_files_recursive(
            &c,
            &policy.control_plane_deny_filenames,
            0,
            &mut scan_budget,
            &mut scan_complete,
            &mut secret_files,
        );
    }
    for rf in &policy.readonly_files {
        if let Some(name) = rf.file_name().and_then(|s| s.to_str()) {
            let lower = name.to_ascii_lowercase();
            if is_generic_secret_filename(&lower, &policy.control_plane_deny_filenames) {
                secret_files.push(canon_best_effort(rf));
            }
        }
    }
    secret_files.sort();
    secret_files.dedup();
    for sf in secret_files {
        args.push("--ro-bind".to_string());
        args.push("/dev/null".to_string());
        args.push(sf.to_string_lossy().to_string());
    }

    let canon_cwd = canon_best_effort(&policy.cwd);
    args.push("--chdir".to_string());
    args.push(canon_cwd.to_string_lossy().to_string());

    args.push("--".to_string());
    args.push(policy.bin.clone());
    args.extend(policy.args.iter().cloned());
    (args, scan_complete)
}

fn apply_policy_env(cmd: &mut Command, policy: &SubprocessPolicy, private_tmp: &Path) {
    let mut safe_exact: Vec<&str> = vec![
        "PATH",
        "USER",
        "LOGNAME",
        "SHELL",
        "TERM",
        "LANG",
        "NO_COLOR",
        "SSL_CERT_FILE",
        "SSL_CERT_DIR",
    ];
    if policy.preserve_host_home_env {
        safe_exact.push("HOME");
    }
    for extra in &policy.allow_env_exact {
        safe_exact.push(extra.as_str());
    }
    let extra_stripped: Vec<&str> = policy
        .extra_stripped_env_keys
        .iter()
        .map(String::as_str)
        .collect();
    apply_allowlist_env(
        cmd,
        &EnvAllowlistPolicy {
            safe_exact: &safe_exact,
            safe_prefixes: &["LC_"],
            provider_prefixes: &[],
            extra_secret_keys: &extra_stripped,
            tainted: true,
        },
    );

    cmd.env("TMPDIR", private_tmp)
        .env("TMP", private_tmp)
        .env("TEMP", private_tmp)
        .env("XDG_CACHE_HOME", private_tmp)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .env("PYTHONUTF8", "1")
        .env(OS_CAGE_ACTIVE_ENV, "1");
    if let Some(ref marker) = policy.cage_marker_env {
        cmd.env(marker, "1");
    }
    if !policy.preserve_host_home_env {
        cmd.env("HOME", private_tmp);
    }

    for (k, v) in &policy.injected_env {
        if !is_forbidden_injected_env_key(k) {
            cmd.env(k, v);
        }
    }
}

/// Builds an OS-kernel caged [`Command`] (`sandbox-exec` on macOS, `bwrap` on Linux) from `policy`.
/// Fails closed if grants overlap protected roots, if an unsupported network mode is requested,
/// or if no OS kernel confinement binary is available on this host.
pub fn build_caged_command(policy: &SubprocessPolicy) -> io::Result<CagedSpawn> {
    let home_dir = std::env::var_os("HOME").map(PathBuf::from);
    validate_policy_grants(policy, home_dir.as_deref())?;

    let private_tmp = allocate_private_cage_tmpdir("osc")?;
    let egress_confined = matches!(
        policy.network,
        NetworkPolicy::Denied | NetworkPolicy::LoopbackOnly { .. }
    );

    #[cfg(target_os = "macos")]
    if Path::new("/usr/bin/sandbox-exec").is_file() {
        let profile = build_seatbelt_profile(policy, &private_tmp, home_dir.as_deref());
        let mut cmd = Command::new("/usr/bin/sandbox-exec");
        cmd.arg("-p")
            .arg(&profile)
            .arg(&policy.bin)
            .args(&policy.args)
            .current_dir(&policy.cwd);
        apply_policy_env(&mut cmd, policy, &private_tmp);
        configure_std_process_group(&mut cmd);
        return Ok(CagedSpawn {
            cmd,
            cleanup_dir: Some(private_tmp),
            meta: RenderedCageMeta {
                backend: "macos-seatbelt",
                rendered_policy: profile,
                egress_confined,
                secret_scan_complete: true,
            },
        });
    }

    #[cfg(target_os = "linux")]
    if Path::new("/usr/bin/bwrap").is_file() {
        if home_dir.is_none() {
            let _ignored = fs::remove_dir_all(&private_tmp);
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Linux os-cage requires `HOME` to be set so host home secrets can be isolated",
            ));
        }
        if matches!(policy.network, NetworkPolicy::LoopbackOnly { .. }) {
            let _ignored = fs::remove_dir_all(&private_tmp);
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                format!(
                    "Linux os-cage `{}` does not support `NetworkPolicy::LoopbackOnly` without a net-bridge (failing closed)",
                    policy.label
                ),
            ));
        }
        let pid_ns = crate::bwrap::bwrap_supports_unshare_pid_proc();
        let (bwrap_args, secret_scan_complete) =
            build_bwrap_args_checked(policy, &private_tmp, home_dir.as_deref(), pid_ns);
        let rendered = bwrap_args.join("\0");
        let mut cmd = Command::new("/usr/bin/bwrap");
        cmd.args(&bwrap_args).current_dir(&policy.cwd);
        apply_policy_env(&mut cmd, policy, &private_tmp);
        configure_std_process_group(&mut cmd);
        return Ok(CagedSpawn {
            cmd,
            cleanup_dir: Some(private_tmp),
            meta: RenderedCageMeta {
                backend: "linux-bwrap",
                rendered_policy: rendered,
                egress_confined,
                secret_scan_complete,
            },
        });
    }

    let _ignored = fs::remove_dir_all(&private_tmp);
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        format!(
            "os-cage for `{}` requires macOS /usr/bin/sandbox-exec or Linux /usr/bin/bwrap (failing closed)",
            policy.label
        ),
    ))
}

fn read_capped_and_drain<R: Read>(mut reader: R, max_bytes: usize) -> (Vec<u8>, bool) {
    let mut captured = Vec::new();
    let mut truncated = false;
    let mut chunk = [0u8; 8192];
    loop {
        match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if captured.len() < max_bytes {
                    let keep = (max_bytes - captured.len()).min(n);
                    if let Some(slice) = chunk.get(..keep) {
                        captured.extend_from_slice(slice);
                    }
                    if keep < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    (captured, truncated)
}

/// Runs a one-shot [`CagedSpawn`] with non-blocking stdin, concurrent drain-past-cap stdout/stderr,
/// wall-clock deadline, unconditional post-exit process-group kill, bounded reader joins, and
/// multi-encoding secret scrubbing BEFORE final truncation.
pub fn run_bounded_caged(
    mut caged: CagedSpawn,
    stdin_bytes: Option<Vec<u8>>,
    max_stdout: usize,
    max_stderr: usize,
    timeout: Duration,
    secrets_to_scrub: &[&str],
) -> Result<BoundedOutput, BoundedRunError> {
    caged
        .cmd
        .stdin(if stdin_bytes.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let mut child = caged.cmd.spawn().map_err(BoundedRunError::Spawn)?;
    let child_pid = child.id();

    let max_needle = build_secret_needles(secrets_to_scrub)
        .first()
        .map(String::len)
        .unwrap_or(0)
        .min(65_536);
    let capture_out_cap = max_stdout.saturating_add(max_needle);
    let capture_err_cap = max_stderr.saturating_add(max_needle);

    if let (Some(bytes), Some(mut stdin)) = (stdin_bytes, child.stdin.take()) {
        drop(thread::spawn(move || {
            let _ignored = stdin.write_all(&bytes);
        }));
    }
    let out_rx = child.stdout.take().map(|out| {
        let (tx, rx) = mpsc::sync_channel(1);
        drop(thread::spawn(move || {
            let _ignored = tx.send(read_capped_and_drain(out, capture_out_cap));
        }));
        rx
    });
    let err_rx = child.stderr.take().map(|err| {
        let (tx, rx) = mpsc::sync_channel(1);
        drop(thread::spawn(move || {
            let _ignored = tx.send(read_capped_and_drain(err, capture_err_cap));
        }));
        rx
    });

    let deadline = Instant::now() + timeout.max(Duration::from_secs(1));
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if Instant::now() >= deadline {
                    terminate_process_group(child_pid, true);
                    let _ignored = child.kill();
                    let _ignored = child.wait();
                    return Err(BoundedRunError::Timeout {
                        timeout_secs: timeout.as_secs().max(1),
                    });
                }
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => {
                terminate_process_group(child_pid, true);
                let _ignored = child.kill();
                let _ignored = child.wait();
                return Err(BoundedRunError::Io(e));
            }
        }
    };

    terminate_process_group(child_pid, true);

    let drain_wait = deadline
        .saturating_duration_since(Instant::now())
        .min(Duration::from_secs(2))
        .max(Duration::from_millis(250));
    let (raw_out, raw_out_trunc) = out_rx
        .and_then(|rx| rx.recv_timeout(drain_wait).ok())
        .unwrap_or_else(|| (Vec::new(), false));
    let (raw_err, raw_err_trunc) = err_rx
        .and_then(|rx| rx.recv_timeout(drain_wait).ok())
        .unwrap_or_else(|| (Vec::new(), false));

    let mut stdout =
        scrub_secrets_multi_encoding(&String::from_utf8_lossy(&raw_out), secrets_to_scrub);
    let mut stderr =
        scrub_secrets_multi_encoding(&String::from_utf8_lossy(&raw_err), secrets_to_scrub);

    let stdout_truncated = raw_out_trunc || stdout.len() > max_stdout;
    if stdout.len() > max_stdout {
        let mut cut = max_stdout;
        while cut > 0 && !stdout.is_char_boundary(cut) {
            cut -= 1;
        }
        stdout.truncate(cut);
    }
    let stderr_truncated = raw_err_trunc || stderr.len() > max_stderr;
    if stderr.len() > max_stderr {
        let mut cut = max_stderr;
        while cut > 0 && !stderr.is_char_boundary(cut) {
            cut -= 1;
        }
        stderr.truncate(cut);
    }

    drop(caged);

    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
        stdout_truncated,
        stderr_truncated,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_policy(cwd: PathBuf, bin: String, args: Vec<String>) -> SubprocessPolicy {
        SubprocessPolicy {
            bin,
            args,
            cwd,
            network: NetworkPolicy::Denied,
            allow_localhost_bind: false,
            daemon_socket: None,
            daemon_loopback_port: None,
            writable_dirs: Vec::new(),
            readonly_dirs: Vec::new(),
            readonly_files: Vec::new(),
            deny_read_paths: Vec::new(),
            protect_git_dirs: Vec::new(),
            extra_ro_home_subpaths: Vec::new(),
            extra_ro_home_files: Vec::new(),
            extra_mach_services: Vec::new(),
            deny_home_subpaths: vec![".control-plane".into()],
            allow_tailscale_socket: false,
            secret_deny_regexes: Vec::new(),
            secret_allow_regexes: Vec::new(),
            control_plane_deny_regexes: Vec::new(),
            control_plane_deny_filenames: Vec::new(),
            injected_env: Vec::new(),
            allow_env_exact: Vec::new(),
            extra_stripped_env_keys: Vec::new(),
            preserve_host_home_env: false,
            cage_marker_env: None,
            label: "unit-test".into(),
        }
    }

    #[test]
    fn bwrap_policy_uses_empty_root_and_tmpfs_proc_without_pid_ns() {
        let tmp = allocate_private_cage_tmpdir("oscp").unwrap_or_else(|e| panic!("{e}"));
        let p = sample_policy(tmp.clone(), "/bin/true".into(), Vec::new());
        let args_no_pid = build_bwrap_args(&p, &tmp, Some(Path::new("/home/u")), false);
        assert!(!args_no_pid
            .windows(3)
            .any(|w| w.first().map(String::as_str) == Some("--ro-bind")
                && w.get(1).map(String::as_str) == Some("/")
                && w.get(2).map(String::as_str) == Some("/")));
        assert!(args_no_pid.iter().any(|a| a == "--new-session"));
        assert!(args_no_pid.iter().any(|a| a == "--unshare-net"));
        assert!(args_no_pid
            .windows(2)
            .any(|w| w.first().map(String::as_str) == Some("--tmpfs")
                && w.get(1).map(String::as_str) == Some("/proc")));
        let _ignored = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn seatbelt_profile_narrows_signal_and_blocks_tmp_readdir() {
        let tmp = allocate_private_cage_tmpdir("oscs").unwrap_or_else(|e| panic!("{e}"));
        let p = sample_policy(tmp.clone(), "/bin/echo".into(), vec!["ok".into()]);
        let sb = build_seatbelt_profile(&p, &tmp, Some(Path::new("/Users/u")));
        assert!(sb.contains("(allow signal (target same-sandbox))"));
        assert!(!sb.contains("(allow mach-lookup)\n"));
        assert!(!sb.contains("com.apple.SecurityServer"));
        assert!(sb.contains("(deny network-outbound)"));
        let _ignored = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn bwrap_rebinds_workspace_under_home_after_home_tmpfs() {
        let fake_home = allocate_private_cage_tmpdir("osch").unwrap_or_else(|e| panic!("{e}"));
        let workspace = fake_home.join("projects/repo");
        let ssh_dir = fake_home.join(".ssh");
        fs::create_dir_all(&workspace).unwrap_or_else(|e| panic!("{e}"));
        fs::create_dir_all(&ssh_dir).unwrap_or_else(|e| panic!("{e}"));
        let tmp = allocate_private_cage_tmpdir("osct").unwrap_or_else(|e| panic!("{e}"));

        let mut p = sample_policy(workspace.clone(), "/bin/true".into(), Vec::new());
        p.writable_dirs.push(workspace.clone());
        let args = build_bwrap_args(&p, &tmp, Some(&fake_home), true);

        let home_s = canon_best_effort(&fake_home).to_string_lossy().to_string();
        let ws_s = canon_best_effort(&workspace).to_string_lossy().to_string();
        let tmpfs_home_idx = args
            .windows(2)
            .position(|w| w.first().map(String::as_str) == Some("--tmpfs") && w.get(1).map(String::as_str) == Some(home_s.as_str()))
            .unwrap_or_else(|| panic!("expected --tmpfs $HOME in {args:?}"));
        let ws_rebind_idx = args
            .windows(3)
            .rposition(|w| {
                w.first().map(String::as_str) == Some("--bind")
                    && w.get(1).map(String::as_str) == Some(ws_s.as_str())
            })
            .unwrap_or_else(|| panic!("expected --bind workspace in {args:?}"));
        assert!(
            ws_rebind_idx > tmpfs_home_idx,
            "workspace under $HOME MUST be re-bound AFTER --tmpfs $HOME"
        );
        let _ignored = fs::remove_dir_all(&fake_home);
        let _ignored = fs::remove_dir_all(&tmp);
    }
}
