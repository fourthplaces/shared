//! `os-cage`: zero-dependency, zero-`unsafe`, zero-`tokio` OS-kernel subprocess caging primitives
//! shared across Fourth Places agent hosts (Mothership, Protozoa).

pub mod bwrap;
pub mod env;
pub mod process;
pub mod seatbelt;
pub mod tmpdir;

/// Returns `true` when the host OS provides a native kernel confinement binary
/// (`/usr/bin/sandbox-exec` on macOS, `/usr/bin/bwrap` on Linux).
pub fn is_os_cage_available() -> bool {
    #[cfg(target_os = "macos")]
    {
        std::path::Path::new("/usr/bin/sandbox-exec").is_file()
    }
    #[cfg(target_os = "linux")]
    {
        std::path::Path::new("/usr/bin/bwrap").is_file()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        false
    }
}
