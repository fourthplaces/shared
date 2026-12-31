//! Crash-safe persistence of small secret files on disk inside a private, owner-controlled
//! application directory.
//!
//! Strictly an OS filesystem leaf: zero crypto algorithms, zero network I/O, zero `tokio`.
//!
//! **Supported trust boundary:** Callers must store secret files inside an owner-controlled
//! directory (never a world-writable shared directory such as `/tmp` directly). Newly created
//! parent directories are provisioned with mode `0o700` on Unix.
//!
//! Security invariants enforced on every read and write:
//! - Refuses symlinks (`O_NOFOLLOW | O_NONBLOCK`), non-regular files, and hardlinks (`nlink != 1`).
//! - Validates `(dev, ino, nlink)` between `lstat` and open-fd `fstat`.
//! - Refuses existing secret files with group/other permission bits (`mode & 0o077 != 0`) on BOTH
//!   read and atomic replacement instead of silently hiding past exposure.
//! - Creates temp files atomically with `O_CREAT | O_EXCL` and mode `0o600`, `fsync`s file bytes,
//!   publishes via atomic `rename` under an advisory lock, and `fsync`s parent directory entries.
//! - Returns all secret bytes inside [`Zeroizing<Vec<u8>>`].

use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use thiserror::Error;
use zeroize::Zeroizing;

const LOCK_WAIT_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_TMP_ATTEMPTS: usize = 32;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Error)]
pub enum SecretFileError {
    #[error("refusing to access secret file through symlink or non-regular file '{path}'")]
    NotRegularFile { path: PathBuf },
    #[error("refusing to access secret file with nlink={nlink} at '{path}'")]
    HardlinkRefused { path: PathBuf, nlink: u64 },
    #[error("refusing to read secret file '{path}' with insecure permissions {mode:04o} (expected 0600)")]
    InsecurePermissions { path: PathBuf, mode: u32 },
    #[error("secret file identity changed during open at '{path}'")]
    IdentityChanged { path: PathBuf },
    #[error("secret file '{path}' exceeds maximum allowed size of {max_bytes} bytes")]
    TooLarge { path: PathBuf, max_bytes: u64 },
    #[error("timed out waiting for secret file init lock '{path}'")]
    LockTimeout { path: PathBuf },
    #[error("failed to allocate unique temp file beside '{path}'")]
    TempAllocationExhausted { path: PathBuf },
    #[error("OS CSPRNG failure: {0}")]
    RandomFailure(String),
    #[error("I/O error at '{path}': {source}")]
    Io {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

struct OwnedTempFile {
    path: PathBuf,
    disarmed: bool,
}

impl OwnedTempFile {
    fn new(path: PathBuf) -> Self {
        Self {
            path,
            disarmed: false,
        }
    }

    fn disarm(&mut self) {
        self.disarmed = true;
    }
}

impl Drop for OwnedTempFile {
    fn drop(&mut self) {
        if !self.disarmed {
            drop(std::fs::remove_file(&self.path));
        }
    }
}

fn io_err(path: &Path, source: std::io::Error) -> SecretFileError {
    SecretFileError::Io {
        path: path.to_path_buf(),
        source,
    }
}

fn sync_dir(dir: &Path) -> Result<(), SecretFileError> {
    #[cfg(unix)]
    {
        let dir_handle = File::open(dir).map_err(|e| io_err(dir, e))?;
        dir_handle.sync_all().map_err(|e| io_err(dir, e))?;
    }
    #[cfg(not(unix))]
    {
        let _ = dir;
    }
    Ok(())
}

fn ensure_parent_dir(path: &Path) -> Result<PathBuf, SecretFileError> {
    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
        _ => PathBuf::from("."),
    };
    if parent == Path::new(".") {
        return Ok(parent);
    }

    // Collect every missing ancestor before creating them so we can fsync all newly created
    // directory entries bottom-up plus the first pre-existing parent.
    let mut missing_ancestors = Vec::new();
    let mut cursor = parent.as_path();
    while !cursor.as_os_str().is_empty() && !cursor.exists() {
        missing_ancestors.push(cursor.to_path_buf());
        match cursor.parent() {
            Some(next) if !next.as_os_str().is_empty() => cursor = next,
            _ => break,
        }
    }
    let existing_anchor = if !missing_ancestors.is_empty() {
        if !cursor.as_os_str().is_empty() && cursor.exists() {
            Some(cursor.to_path_buf())
        } else {
            Some(PathBuf::from("."))
        }
    } else {
        None
    };

    if !missing_ancestors.is_empty() {
        std::fs::create_dir_all(&parent).map_err(|e| io_err(&parent, e))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            for dir in &missing_ancestors {
                std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                    .map_err(|e| io_err(dir, e))?;
            }
        }
        for dir in &missing_ancestors {
            sync_dir(dir)?;
        }
        if let Some(anchor) = existing_anchor {
            sync_dir(&anchor)?;
        }
    }
    Ok(parent)
}

fn lock_path_for(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".lock");
    PathBuf::from(os)
}

fn temp_path_for(path: &Path, salt: u64) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".tmp.{pid}.{seq}.{salt:016x}"));
    PathBuf::from(os)
}

fn create_exclusive_0600(path: &Path) -> std::io::Result<File> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)
}

fn acquire_init_lock(lock_path: &Path) -> Result<File, SecretFileError> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = opts.open(lock_path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return SecretFileError::NotRegularFile {
                path: lock_path.to_path_buf(),
            };
        }
        io_err(lock_path, e)
    })?;
    let fmeta = file.metadata().map_err(|e| io_err(lock_path, e))?;
    if !fmeta.is_file() {
        return Err(SecretFileError::NotRegularFile {
            path: lock_path.to_path_buf(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if fmeta.nlink() != 1 {
            return Err(SecretFileError::HardlinkRefused {
                path: lock_path.to_path_buf(),
                nlink: fmeta.nlink(),
            });
        }
    }
    let deadline = Instant::now() + LOCK_WAIT_TIMEOUT;
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(std::fs::TryLockError::WouldBlock) => {
                if Instant::now() >= deadline {
                    return Err(SecretFileError::LockTimeout {
                        path: lock_path.to_path_buf(),
                    });
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Err(std::fs::TryLockError::Error(e)) => return Err(io_err(lock_path, e)),
        }
    }
}

fn random_u64() -> Result<u64, SecretFileError> {
    let mut buf = [0_u8; 8];
    getrandom::getrandom(&mut buf).map_err(|e| SecretFileError::RandomFailure(e.to_string()))?;
    Ok(u64::from_le_bytes(buf))
}

/// Validates that any pre-existing target file is a regular, un-hardlinked, private (`0600`)
/// file before overwriting it, so atomic replacement never conceals prior exposure or leaves
/// another hardlink holding the old secret.
fn validate_existing_target_if_present(path: &Path) -> Result<(), SecretFileError> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_file() {
                return Err(SecretFileError::NotRegularFile {
                    path: path.to_path_buf(),
                });
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::{MetadataExt, PermissionsExt};
                if meta.nlink() != 1 {
                    return Err(SecretFileError::HardlinkRefused {
                        path: path.to_path_buf(),
                        nlink: meta.nlink(),
                    });
                }
                let mode = meta.permissions().mode() & 0o777;
                if (mode & 0o077) != 0 {
                    return Err(SecretFileError::InsecurePermissions {
                        path: path.to_path_buf(),
                        mode,
                    });
                }
            }
            Ok(())
        }
        Err(err) if err.kind() == ErrorKind::NotFound => Ok(()),
        Err(err) => Err(io_err(path, err)),
    }
}

/// Read an existing secret file with single-descriptor validation (`O_NOFOLLOW | O_NONBLOCK`,
/// `lstat` + `fstat` match, symlink/hardlink refusal, strict `0o600` permission verification, and
/// hard byte bound).
pub fn read_secret_file(path: &Path, max_bytes: u64) -> Result<Zeroizing<Vec<u8>>, SecretFileError> {
    let lmeta = std::fs::symlink_metadata(path).map_err(|e| io_err(path, e))?;
    if lmeta.file_type().is_symlink() || !lmeta.is_file() {
        return Err(SecretFileError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if lmeta.nlink() != 1 {
            return Err(SecretFileError::HardlinkRefused {
                path: path.to_path_buf(),
                nlink: lmeta.nlink(),
            });
        }
    }

    let mut open_opts = OpenOptions::new();
    open_opts.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        open_opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = open_opts.open(path).map_err(|e| {
        #[cfg(unix)]
        if e.raw_os_error() == Some(libc::ELOOP) {
            return SecretFileError::NotRegularFile {
                path: path.to_path_buf(),
            };
        }
        io_err(path, e)
    })?;
    let fmeta = file.metadata().map_err(|e| io_err(path, e))?;
    if !fmeta.is_file() {
        return Err(SecretFileError::NotRegularFile {
            path: path.to_path_buf(),
        });
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if fmeta.dev() != lmeta.dev() || fmeta.ino() != lmeta.ino() || fmeta.nlink() != 1 {
            return Err(SecretFileError::IdentityChanged {
                path: path.to_path_buf(),
            });
        }
        let mode = fmeta.permissions().mode() & 0o777;
        if (mode & 0o077) != 0 {
            return Err(SecretFileError::InsecurePermissions {
                path: path.to_path_buf(),
                mode,
            });
        }
    }

    let file_len = fmeta.len();
    if file_len > max_bytes {
        return Err(SecretFileError::TooLarge {
            path: path.to_path_buf(),
            max_bytes,
        });
    }
    let exact_len = usize::try_from(file_len).map_err(|_overflow| SecretFileError::TooLarge {
        path: path.to_path_buf(),
        max_bytes,
    })?;
    // Pre-allocate the exact buffer once inside `Zeroizing<Vec<u8>>` so secret bytes are NEVER
    // copied across heap reallocations (leaving unzeroed heap remnants).
    let mut buf = Zeroizing::new(vec![0_u8; exact_len]);
    let mut file = file;
    let mut pos = 0_usize;
    while let Some(dst) = buf.get_mut(pos..) {
        if dst.is_empty() {
            break;
        }
        let n = match file.read(dst) {
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_err(path, e)),
        };
        if n == 0 {
            break;
        }
        pos = pos.saturating_add(n);
    }
    if pos < exact_len {
        return Err(SecretFileError::IdentityChanged {
            path: path.to_path_buf(),
        });
    }
    let mut extra = [0_u8; 1];
    let extra_read = loop {
        match file.read(&mut extra) {
            Ok(n) => break n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(io_err(path, e)),
        }
    };
    if extra_read > 0 {
        return Err(SecretFileError::IdentityChanged {
            path: path.to_path_buf(),
        });
    }
    Ok(buf)
}

fn publish_atomic_locked(
    path: &Path,
    parent: &Path,
    bytes: &[u8],
) -> Result<(), SecretFileError> {
    validate_existing_target_if_present(path)?;
    let base_salt = random_u64()?;
    let (mut tmp_file, mut tmp_guard) = {
        let mut created = None;
        for attempt in 0..MAX_TMP_ATTEMPTS {
            let candidate = temp_path_for(path, base_salt.wrapping_add(attempt as u64));
            match create_exclusive_0600(&candidate) {
                Ok(f) => {
                    created = Some((f, OwnedTempFile::new(candidate)));
                    break;
                }
                Err(err) if err.kind() == ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(io_err(&candidate, err)),
            }
        }
        created.ok_or_else(|| SecretFileError::TempAllocationExhausted {
            path: path.to_path_buf(),
        })?
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tmp_file
            .set_permissions(std::fs::Permissions::from_mode(0o600))
            .map_err(|e| io_err(&tmp_guard.path, e))?;
    }
    tmp_file
        .write_all(bytes)
        .map_err(|e| io_err(&tmp_guard.path, e))?;
    tmp_file
        .sync_all()
        .map_err(|e| io_err(&tmp_guard.path, e))?;
    drop(tmp_file);

    std::fs::rename(&tmp_guard.path, path).map_err(|e| io_err(path, e))?;
    tmp_guard.disarm();
    sync_dir(parent)?;
    Ok(())
}

/// Atomically write `bytes` to `path` with strict `0o600` creation, file `fsync`, atomic `rename`,
/// and parent directory `fsync`. Refuses to overwrite symlinks, hardlinks, or exposed targets.
pub fn write_secret_file_atomic(path: &Path, bytes: &[u8]) -> Result<(), SecretFileError> {
    validate_existing_target_if_present(path)?;
    let parent = ensure_parent_dir(path)?;
    let _lock = acquire_init_lock(&lock_path_for(path))?;
    publish_atomic_locked(path, &parent, bytes)
}

/// Load an existing secret file from `path`, or atomically initialize it via `generate` under
/// an advisory lock so concurrent startups converge on the exact same secret bytes.
pub fn load_or_create_secret_file<F, E>(
    path: &Path,
    max_bytes: u64,
    generate: F,
) -> Result<Zeroizing<Vec<u8>>, SecretFileError>
where
    F: FnOnce() -> Result<Zeroizing<Vec<u8>>, E>,
    E: std::fmt::Display,
{
    match std::fs::symlink_metadata(path) {
        Ok(_) => return read_secret_file(path, max_bytes),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(io_err(path, err)),
    }

    let parent = ensure_parent_dir(path)?;
    let _lock = acquire_init_lock(&lock_path_for(path))?;

    match std::fs::symlink_metadata(path) {
        Ok(_) => return read_secret_file(path, max_bytes),
        Err(err) if err.kind() == ErrorKind::NotFound => {}
        Err(err) => return Err(io_err(path, err)),
    }

    let generated = generate().map_err(|e| SecretFileError::RandomFailure(e.to_string()))?;
    if (generated.len() as u64) > max_bytes {
        return Err(SecretFileError::TooLarge {
            path: path.to_path_buf(),
            max_bytes,
        });
    }
    publish_atomic_locked(path, &parent, generated.as_slice())?;
    Ok(generated)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn load_or_create_is_idempotent_and_enforces_0600() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("identity.key");

        let first = load_or_create_secret_file(&path, 256, || {
            Ok::<_, std::convert::Infallible>(Zeroizing::new(b"super-secret-value\n".to_vec()))
        })
        .unwrap();
        assert_eq!(first.as_slice(), b"super-secret-value\n");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let second = load_or_create_secret_file(&path, 256, || {
            Ok::<_, std::convert::Infallible>(Zeroizing::new(b"should-never-overwrite".to_vec()))
        })
        .unwrap();
        assert_eq!(second.as_slice(), first.as_slice());
    }

    #[test]
    fn refuses_oversize_symlinks_hardlinks_and_insecure_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("small.key");
        write_secret_file_atomic(&path, b"0123456789").unwrap();
        assert!(matches!(
            read_secret_file(&path, 5),
            Err(SecretFileError::TooLarge { .. })
        ));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let exposed = dir.path().join("exposed.key");
            write_secret_file_atomic(&exposed, b"leaked").unwrap();
            std::fs::set_permissions(&exposed, std::fs::Permissions::from_mode(0o644)).unwrap();
            assert!(matches!(
                read_secret_file(&exposed, 256),
                Err(SecretFileError::InsecurePermissions { mode: 0o644, .. })
            ));
            // Writing over an exposed secret file MUST also fail rather than conceal exposure!
            assert!(matches!(
                write_secret_file_atomic(&exposed, b"overwrite"),
                Err(SecretFileError::InsecurePermissions { mode: 0o644, .. })
            ));

            let link = dir.path().join("sym.key");
            std::os::unix::fs::symlink(&path, &link).unwrap();
            assert!(matches!(
                read_secret_file(&link, 256),
                Err(SecretFileError::NotRegularFile { .. })
            ));
            assert!(matches!(
                write_secret_file_atomic(&link, b"nope"),
                Err(SecretFileError::NotRegularFile { .. })
            ));

            let hard = dir.path().join("hard.key");
            std::fs::hard_link(&path, &hard).unwrap();
            assert!(matches!(
                read_secret_file(&path, 256),
                Err(SecretFileError::HardlinkRefused { nlink: 2, .. })
            ));
            assert!(matches!(
                write_secret_file_atomic(&path, b"overwrite-hard"),
                Err(SecretFileError::HardlinkRefused { nlink: 2, .. })
            ));
        }
    }

    #[test]
    fn concurrent_initializers_converge_to_single_secret() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("race.key");

        let mut handles = Vec::new();
        for idx in 0_u8..8 {
            let p = path.clone();
            handles.push(std::thread::spawn(move || {
                load_or_create_secret_file(&p, 64, || {
                    Ok::<_, std::convert::Infallible>(Zeroizing::new(
                        format!("winner-{idx}\n").into_bytes(),
                    ))
                })
                .unwrap()
            }));
        }
        let results: Vec<Vec<u8>> = handles
            .into_iter()
            .map(|h| h.join().unwrap().to_vec())
            .collect();
        let first = results.first().unwrap();
        for item in &results {
            assert_eq!(item, first);
        }
    }
}
