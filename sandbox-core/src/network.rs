//! Rootless user-space networking for `online` sessions.
//!
//! When `slirp4netns` is available it is launched from the host side against
//! the supervisor's network namespace. It creates and configures a TAP device
//! (`burnbox0`, 10.0.2.100/24) inside that namespace, so the target gets
//! user-mode TCP/IP without needing a veth pair, a bridge, or host privileges.
//!
//! Entering the namespace: slirp4netns resolves the target via
//! `/proc/<pid>/ns/net`, which is only readable when the supervisor is
//! dumpable (it is made so with `PR_SET_DUMPABLE` after its uid/gid maps are
//! written). slirp4netns 1.3.x also accepts `PID|PATH|FD` with
//! `--netns-type=path`; a namespace fd obtained over `SCM_RIGHTS` could be
//! addressed as `/proc/self/fd/<n>` if path-based entry ever fails. The
//! dumpable handshake is preferred because it needs no fd passing.
//!
//! Readiness is synchronized through an inherited `--ready-fd`: slirp4netns
//! writes one byte to it once the interface is up, and the parent waits for
//! that byte before releasing the supervisor to exec the target. This
//! guarantees the target never observes a half-configured namespace.
//!
//! If the binary is missing (or fails to start), online sessions keep the
//! previous loopback-only behavior and emit an explicit stderr warning.
//! `offline` sessions never call into this module: their isolation assertion
//! would reject the external interface.

use nix::errno::Errno;
use nix::libc;
use nix::poll::{poll, PollFd, PollFlags};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::os::fd::{BorrowedFd, RawFd};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// Exact stderr warning emitted when slirp4netns cannot be found.
pub const SLIRP_MISSING_WARNING: &str = "Warning: slirp4netns not found; network isolation is strict loopback only. Install slirp4netns for live URL fetching.";

/// Interface created inside the sandbox network namespace.
pub const TAP_NAME: &str = "burnbox0";

/// Optional override for packagers and tests that install slirp4netns off PATH.
pub const SLIRP_OVERRIDE_ENV: &str = "BURNBOX_SLIRP4NETNS";

/// How slirp4netns is told which network namespace to enter.
pub enum Target {
    /// Enter the netns of this host PID via /proc/<pid>/ns/net.
    Pid(i32),
    /// Enter a netns addressed by an inherited file descriptor (passed to
    /// slirp via `/proc/self/fd/<n>` with `--netns-type=path`).
    NetnsFd(RawFd),
}

/// Maximum time to wait for slirp4netns to finish configuring the tap device.
const READY_TIMEOUT: Duration = Duration::from_secs(5);

/// Whether a path is a regular file with at least one execute bit set.
fn is_executable(path: &Path) -> bool {
    fs::metadata(path)
        .map(|metadata| metadata.is_file() && metadata.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

/// Search a PATH-like string for an executable named `name`.
///
/// `path` is injectable so the lookup can be unit tested without mutating the
/// process-wide PATH (which would race with parallel tests).
pub fn find_in_path(name: &OsStr, path: Option<&OsStr>) -> Option<PathBuf> {
    let path: OsString = match path {
        Some(value) => value.to_os_string(),
        None => std::env::var_os("PATH")?,
    };
    std::env::split_paths(&path)
        .map(|dir| dir.join(name))
        .find(|candidate| is_executable(candidate))
}

/// Locate the slirp4netns binary, honoring the optional path override.
pub fn find_slirp4netns() -> Option<PathBuf> {
    if let Some(value) = std::env::var_os(SLIRP_OVERRIDE_ENV) {
        let path = PathBuf::from(value);
        if is_executable(&path) {
            return Some(path);
        }
        eprintln!(
            "burnbox-core: warning: {SLIRP_OVERRIDE_ENV}={} is not executable; ignoring",
            path.display()
        );
    }
    find_in_path(OsStr::new("slirp4netns"), None)
}

/// A running slirp4netns helper. Killing it on drop tears down the tap device
/// with the namespace, so no host state survives the session.
pub struct Slirp {
    child: Child,
}

impl Slirp {
    /// Wait for the single readiness byte on the parent-held read end of the
    /// readiness pipe. slirp4netns writes to `--ready-fd`, which the caller
    /// points at the write end of this pipe.
    pub fn wait_ready(&mut self, ready_fd: RawFd) -> Result<(), String> {
        let deadline = Instant::now() + READY_TIMEOUT;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err("timed out waiting for slirp4netns readiness".to_string());
            }
            // Poll in short slices so the deadline is rechecked without
            // relying on a platform-specific maximum timeout width.
            let timeout_ms: u16 = remaining
                .as_millis()
                .min(100)
                .try_into()
                .expect("poll slice fits in u16");
            let mut fds = [PollFd::new(unsafe { BorrowedFd::borrow_raw(ready_fd) }, PollFlags::POLLIN)];
            match poll(&mut fds, timeout_ms) {
                Ok(0) => continue,
                Ok(_) => {}
                Err(Errno::EINTR) => continue,
                Err(error) => return Err(format!("poll ready fd: {error}")),
            }
            let mut byte = [0u8; 1];
            // SAFETY: ready_fd is the live read end owned by the caller.
            let count = unsafe { libc::read(ready_fd, byte.as_mut_ptr().cast(), 1) };
            match count {
                0 => {
                    // The write end closed: slirp exited. Surface why.
                    let exit = match self.child.try_wait() {
                        Ok(Some(status)) => format!("slirp4netns exited ({status})"),
                        Ok(None) => "slirp4netns closed the ready fd while still running".to_string(),
                        Err(error) => format!("slirp4netns wait failed: {error}"),
                    };
                    return Err(format!(
                        "{exit}; it could not enter the network namespace (check /proc/<pid>/ns/net access, see its stderr above)"
                    ));
                }
                1 => return Ok(()),
                _ if Errno::last() == Errno::EINTR => continue,
                _ => return Err(format!("read ready fd: {}", Errno::last())),
            }
        }
    }
}

impl Drop for Slirp {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Spawn slirp4netns against the target network namespace.
///
/// `--configure` brings `burnbox0` up with 10.0.2.100/24 and the default
/// slirp gateway/DNS; `--ready-fd` points at the inherited write end of the
/// parent's readiness pipe so the parent can synchronize before exec. A
/// [`Target::NetnsFd`] is addressed as `/proc/self/fd/<n>` with
/// `--netns-type=path`, so the fd must not be close-on-exec.
pub fn start(target: Target, binary: &Path, ready_fd: RawFd) -> Result<Slirp, String> {
    let mut command = Command::new(binary);
    command
        .arg("--configure")
        .arg(format!("--ready-fd={ready_fd}"));
    match target {
        Target::Pid(pid) => {
            command.arg(pid.to_string());
        }
        Target::NetnsFd(fd) => {
            command
                .arg("--netns-type=path")
                .arg(format!("/proc/self/fd/{fd}"));
        }
    }
    command.arg(TAP_NAME);
    let child = command
        .stdout(Stdio::null())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| format!("spawn {}: {error}", binary.display()))?;
    Ok(Slirp { child })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::Permissions;
    use std::path::Path;
    use std::sync::atomic::{AtomicU32, Ordering};

    static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

    fn temp_dir(name: &str) -> PathBuf {
        // No ':' in the name: PATH is colon-separated on Unix.
        let path = std::env::temp_dir().join(format!(
            "burnbox-net-{name}-{}-{}",
            std::process::id(),
            NEXT_DIR.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        path
    }

    #[test]
    fn find_in_path_finds_an_executable() {
        let dir = temp_dir("find");
        let binary = dir.join("slirp4netns");
        fs::write(&binary, "#!/bin/sh\n").expect("write stub");
        fs::set_permissions(&binary, Permissions::from_mode(0o755)).expect("chmod");
        let path = OsStr::new(&dir);
        assert_eq!(find_in_path(OsStr::new("slirp4netns"), Some(path)), Some(binary));
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn find_in_path_ignores_non_executables_and_missing_entries() {
        let dir = temp_dir("non-exec");
        let binary = dir.join("slirp4netns");
        fs::write(&binary, "#!/bin/sh\n").expect("write stub");
        fs::set_permissions(&binary, Permissions::from_mode(0o644)).expect("chmod");
        let path = OsStr::new(&dir);
        assert_eq!(find_in_path(OsStr::new("slirp4netns"), Some(path)), None);
        assert_eq!(find_in_path(OsStr::new("absent"), Some(path)), None);
        assert_eq!(find_in_path(OsStr::new("slirp4netns"), Some(OsStr::new("/nonexistent"))), None);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn missing_warning_matches_the_required_text() {
        assert_eq!(
            SLIRP_MISSING_WARNING,
            "Warning: slirp4netns not found; network isolation is strict loopback only. Install slirp4netns for live URL fetching."
        );
        assert_eq!(TAP_NAME, "burnbox0");
        assert!(Path::new(TAP_NAME).is_relative());
    }
}
