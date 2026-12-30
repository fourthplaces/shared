# os-cage

Zero-dependency, `#![forbid(unsafe_code)]`, zero-`tokio` OS-kernel subprocess caging primitives shared across Fourth Places agent daemons (Mothership, Protozoa).

## What it owns

- **`os_cage::is_os_cage_available()`** — detects `/usr/bin/sandbox-exec` (macOS) or `/usr/bin/bwrap` (Linux).
- **`os_cage::env`** — canonical ambient-secret environment variable detection (`is_ambient_secret_env_key`), denylist key filtering for `tokio::process::Command` / `std::process::Command` (`ambient_secret_keys_to_remove`), and allowlist-first scrubbing (`apply_allowlist_env`).
- **`os_cage::seatbelt`** — macOS Sandbox Profile Language (SBPL) literal escaping (`escape_sbpl_str`, `escape_sbpl_path`) and composable rule helpers.
- **`os_cage::bwrap`** — cached Linux `bwrap` `--unshare-pid` + `--proc /proc` capability probe (`bwrap_supports_unshare_pid_proc`) for Firecracker / container kernels (e.g. Fly.io Sprites) and flag normalizer (`apply_pid_namespace_flag`).
- **`os_cage::tmpdir`** — short `0700` canonicalized private cage temp directories (`allocate_private_cage_tmpdir`) that stay well under macOS's 104-byte Unix domain socket `SUN_LEN` cap.
- **`os_cage::process`** — zero-`unsafe` process-group setup (`configure_std_process_group`) and tree termination (`terminate_process_group`).

## What stays in consumers

Product-specific cage policy (which provider dirs are writable, worktree layout, Airlock proxy ports, vendor CLI arguments) remains strictly in each consumer crate.
