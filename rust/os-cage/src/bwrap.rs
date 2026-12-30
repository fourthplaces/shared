//! Linux `bwrap` (bubblewrap) kernel-capability probing and flag helpers.

/// Returns `true` when Linux `/usr/bin/bwrap` supports combining `--unshare-pid` with
/// `--proc /proc` on this host kernel.
///
/// On nested Firecracker/container kernels (e.g. Fly.io Sprites) where `fs_fully_visible` forbids
/// mounting a fresh `/proc` inside `--unshare-pid` (`EPERM`), this returns `false` (cached once
/// per process) so callers can omit `--unshare-pid` while preserving every mount-namespace fence.
pub fn bwrap_supports_unshare_pid_proc() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::process::{Command, Stdio};
        use std::sync::OnceLock;

        static SUPPORTED: OnceLock<bool> = OnceLock::new();
        *SUPPORTED.get_or_init(|| {
            Command::new("/usr/bin/bwrap")
                .args([
                    "--unshare-pid",
                    "--ro-bind",
                    "/",
                    "/",
                    "--dev",
                    "/dev",
                    "--proc",
                    "/proc",
                    "--tmpfs",
                    "/tmp",
                    "--",
                    "/bin/true",
                ])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false)
        })
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// Ensures `args` (the slice of `bwrap` flags *before* `--`) contains `--unshare-pid` iff the
/// host kernel supports it, and removes `--unshare-pid` otherwise.
pub fn apply_pid_namespace_flag(args: &mut Vec<String>) {
    apply_pid_namespace_flag_with(args, bwrap_supports_unshare_pid_proc());
}

/// Deterministic helper for [`apply_pid_namespace_flag`].
pub fn apply_pid_namespace_flag_with(args: &mut Vec<String>, supported: bool) {
    if supported {
        if !args.iter().any(|a| a == "--unshare-pid") {
            args.push("--unshare-pid".to_string());
        }
    } else {
        args.retain(|a| a != "--unshare-pid");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toggles_unshare_pid_cleanly() {
        let mut args = vec!["--ro-bind".to_string(), "/".to_string(), "/".to_string()];
        apply_pid_namespace_flag_with(&mut args, true);
        assert!(args.iter().any(|a| a == "--unshare-pid"));
        // Idempotent: never duplicates.
        apply_pid_namespace_flag_with(&mut args, true);
        assert_eq!(args.iter().filter(|a| *a == "--unshare-pid").count(), 1);

        apply_pid_namespace_flag_with(&mut args, false);
        assert!(!args.iter().any(|a| a == "--unshare-pid"));
    }
}
