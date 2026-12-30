//! Zero-`unsafe` process-group configuration and tree teardown helpers.

use std::process::{Command, Stdio};

/// Configures a [`std::process::Command`] to run as the leader of its own process group on Unix
/// so timeouts and cancellation can terminate its entire child/grandchild tree cleanly.
pub fn configure_std_process_group(cmd: &mut Command) {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    #[cfg(not(unix))]
    {
        let _ = cmd;
    }
}

/// Signals an entire process group (`pgid`) without `unsafe` FFI:
/// - `force == false`: `SIGINT` (polite interrupt)
/// - `force == true`: `SIGKILL` (unconditional tree termination)
///
/// Refuses `pgid <= 1` fail-closed so a caller can never accidentally signal init or its own
/// parent session.
pub fn terminate_process_group(pgid: u32, force: bool) {
    if pgid <= 1 {
        return;
    }
    #[cfg(unix)]
    {
        let sig = if force { "KILL" } else { "INT" };
        let target = format!("-{pgid}");
        let _ = Command::new("/bin/kill")
            .args(["-s", sig, &target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .ok();
    }
    #[cfg(windows)]
    {
        let pid_str = pgid.to_string();
        let mut args = vec!["/PID", &pid_str, "/T"];
        if force {
            args.push("/F");
        }
        let _ = Command::new("taskkill")
            .args(&args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (pgid, force);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn refuses_zero_and_init_pgid() {
        // Must be a safe no-op and never signal PID 0 or 1.
        terminate_process_group(0, true);
        terminate_process_group(1, true);
    }
}
