//! Short, canonicalized `0700` private temporary directories for OS-caged subprocesses.

use std::fs;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

/// Allocates a unique, short, canonicalized `0700` private cage temp directory under `/tmp`
/// (Unix) or `std::env::temp_dir()` (non-Unix).
///
/// Keeping the path short (e.g. `/private/tmp/pz-<pid>-<seq>`, ~24 bytes) guarantees that tools
/// creating Unix domain sockets inside `$TMPDIR` (such as `tsx` IPC sockets) never exceed macOS's
/// 104-byte `SUN_LEN` path limit (`listen EINVAL`).
pub fn allocate_private_cage_tmpdir(prefix: &str) -> io::Result<PathBuf> {
    static COUNTER: AtomicU64 = AtomicU64::new(1);
    let seq = COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let clean_prefix: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(12)
        .collect();
    let tag = if clean_prefix.is_empty() {
        "cg"
    } else {
        clean_prefix.as_str()
    };
    #[cfg(unix)]
    let root = PathBuf::from("/tmp");
    #[cfg(not(unix))]
    let root = std::env::temp_dir();
    let dir = root.join(format!("{tag}-{pid}-{seq}"));
    fs::create_dir_all(&dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o700))?;
    }
    Ok(fs::canonicalize(&dir).unwrap_or(dir))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_short_unique_0700_dirs() {
        let a = allocate_private_cage_tmpdir("pz").unwrap_or_else(|e| panic!("alloc a: {e}"));
        let b = allocate_private_cage_tmpdir("pz").unwrap_or_else(|e| panic!("alloc b: {e}"));
        assert_ne!(a, b);
        assert!(a.is_dir());
        assert!(a.to_string_lossy().len() < 48);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&a)
                .map(|m| m.permissions().mode() & 0o777)
                .unwrap_or(0);
            assert_eq!(mode, 0o700);
        }
        fs::remove_dir_all(&a).ok();
        fs::remove_dir_all(&b).ok();
    }
}
