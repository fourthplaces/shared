//! Cryptographically random, exclusive, non-symlink, `0700` private temporary directories
//! for OS-caged subprocesses (zero external dependencies, zero `unsafe`).

#[cfg(not(unix))]
use std::collections::hash_map::RandomState;
use std::fmt::Write as _;
use std::fs;
#[cfg(not(unix))]
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::path::{Path, PathBuf};

/// Fills `buf` with cryptographically strong OS random bytes from `/dev/urandom` on Unix
/// (failing closed on Unix if `/dev/urandom` cannot be read) or a `RandomState`-seeded
/// fallback on non-Unix platforms.
fn fill_random_bytes(buf: &mut [u8]) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Read;
        let mut f = fs::File::open("/dev/urandom")?;
        f.read_exact(buf)?;
        Ok(())
    }
    #[cfg(not(unix))]
    {
        let mut offset = 0usize;
        while offset < buf.len() {
            let mut h = RandomState::new().build_hasher();
            h.write_usize(offset);
            let bytes = h.finish().to_le_bytes();
            let take = (buf.len() - offset).min(bytes.len());
            if let (Some(dst), Some(src)) =
                (buf.get_mut(offset..offset + take), bytes.get(..take))
            {
                dst.copy_from_slice(src);
            }
            offset += take;
        }
        Ok(())
    }
}

/// Allocates a unique, short, canonicalized `0700` private cage temp directory under `/tmp`
/// (Unix) or `std::env::temp_dir()` (non-Unix), falling back to `$TMPDIR` only when `/tmp`
/// itself returns `PermissionDenied` (e.g. inside an outer OS cage).
///
/// Keeping the path short (e.g. `/private/tmp/cg-<16-hex>`, ~32 bytes) guarantees that tools
/// creating Unix domain sockets inside `$TMPDIR` never exceed macOS's 104-byte `SUN_LEN`
/// path limit (`listen EINVAL`), while 64 bits of CSPRNG entropy + exclusive `mkdir(0o700)` +
/// `symlink_metadata` verification prevents pre-creation and symlink hijack attacks.
pub fn allocate_private_cage_tmpdir(prefix: &str) -> io::Result<PathBuf> {
    allocate_private_cage_tmpdir_in(prefix, None)
}

/// Variant of [`allocate_private_cage_tmpdir`] accepting an explicit optional parent directory.
pub fn allocate_private_cage_tmpdir_in(
    prefix: &str,
    base_dir: Option<&Path>,
) -> io::Result<PathBuf> {
    let clean_prefix: String = prefix
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .take(10)
        .collect();
    let tag = if clean_prefix.is_empty() {
        "cg"
    } else {
        clean_prefix.as_str()
    };

    let root: PathBuf = if let Some(b) = base_dir {
        b.to_path_buf()
    } else {
        #[cfg(unix)]
        {
            if std::env::var_os(crate::env::OS_CAGE_ACTIVE_ENV).is_some() {
                std::env::temp_dir()
            } else {
                PathBuf::from("/tmp")
            }
        }
        #[cfg(not(unix))]
        {
            std::env::temp_dir()
        }
    };

    enum AllocErr {
        ParentDenied(io::Error),
        Fatal(io::Error),
    }

    let try_in_root = |parent: &Path| -> Result<PathBuf, AllocErr> {
        for _ in 0..16 {
            let mut rnd = [0u8; 8];
            fill_random_bytes(&mut rnd).map_err(AllocErr::Fatal)?;
            let mut hex = String::with_capacity(16);
            for b in rnd {
                let _ignored = write!(&mut hex, "{b:02x}");
            }
            let candidate = parent.join(format!("{tag}-{hex}"));
            let mut builder = fs::DirBuilder::new();
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                builder.mode(0o700);
            }
            match builder.create(&candidate) {
                Ok(()) => {
                    let meta = fs::symlink_metadata(&candidate).map_err(|e| {
                        let _ignored = fs::remove_dir_all(&candidate);
                        AllocErr::Fatal(e)
                    })?;
                    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
                        let _ignored = fs::remove_dir_all(&candidate);
                        return Err(AllocErr::Fatal(io::Error::new(
                            io::ErrorKind::InvalidData,
                            "allocated tmpdir is not a regular directory",
                        )));
                    }
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        if let Err(e) =
                            fs::set_permissions(&candidate, fs::Permissions::from_mode(0o700))
                        {
                            let _ignored = fs::remove_dir_all(&candidate);
                            return Err(AllocErr::Fatal(e));
                        }
                        let checked = fs::symlink_metadata(&candidate).map_err(|e| {
                            let _ignored = fs::remove_dir_all(&candidate);
                            AllocErr::Fatal(e)
                        })?;
                        if checked.file_type().is_symlink()
                            || (checked.permissions().mode() & 0o777) != 0o700
                        {
                            let _ignored = fs::remove_dir_all(&candidate);
                            return Err(AllocErr::Fatal(io::Error::new(
                                io::ErrorKind::PermissionDenied,
                                "failed verifying 0700 mode on private tmpdir",
                            )));
                        }
                    }
                    return Ok(fs::canonicalize(&candidate).unwrap_or(candidate));
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
                    return Err(AllocErr::ParentDenied(e));
                }
                Err(e) => return Err(AllocErr::Fatal(e)),
            }
        }
        Err(AllocErr::Fatal(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "exhausted retries allocating unique private tmpdir",
        )))
    };

    match try_in_root(&root) {
        Ok(dir) => Ok(dir),
        Err(AllocErr::ParentDenied(e)) if base_dir.is_none() => {
            let fallback_root = std::env::temp_dir();
            if fallback_root == root {
                return Err(e);
            }
            match try_in_root(&fallback_root) {
                Ok(dir) => Ok(dir),
                Err(AllocErr::ParentDenied(err) | AllocErr::Fatal(err)) => Err(err),
            }
        }
        Err(AllocErr::ParentDenied(e) | AllocErr::Fatal(e)) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allocates_short_random_unique_0700_non_symlink_dirs() {
        let a = allocate_private_cage_tmpdir("pz").unwrap_or_else(|e| panic!("alloc a: {e}"));
        let b = allocate_private_cage_tmpdir("pz").unwrap_or_else(|e| panic!("alloc b: {e}"));
        assert_ne!(a, b);
        assert!(a.is_dir());
        assert!(a.to_string_lossy().len() < 48);
        let name = a
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or_default();
        let hex = name.strip_prefix("pz-").unwrap_or_default();
        assert_eq!(hex.len(), 16);
        assert!(hex.chars().all(|c| c.is_ascii_hexdigit()));
        let meta = fs::symlink_metadata(&a).unwrap_or_else(|e| panic!("meta: {e}"));
        assert!(!meta.file_type().is_symlink());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(meta.permissions().mode() & 0o777, 0o700);
        }
        let _ignored = fs::remove_dir_all(&a);
        let _ignored = fs::remove_dir_all(&b);
    }
}
