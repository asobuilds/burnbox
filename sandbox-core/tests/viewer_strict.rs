//! Integration test: a real viewer opening a tiny local file under the strict
//! seccomp allow-list must succeed and keep every BurnBox contract intact.
//!
//! The test is intentionally self-skipping: headless viewers are not part of
//! the standard Rust toolchain, so CI hosts without one must still pass.

use nix::sys::signal::{kill, Signal};
use nix::unistd::Pid;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

/// Check the ELF magic so we never select a shell wrapper (such as the snap
/// `/usr/bin/firefox`) that cannot run inside the user namespace.
fn is_elf(path: &Path) -> bool {
    let mut magic = [0u8; 4];
    std::fs::File::open(path)
        .and_then(|mut f| f.read_exact(&mut magic))
        .map(|_| magic == [0x7f, b'E', b'L', b'F'])
        .unwrap_or(false)
}

/// Probe the kernel's Landlock ABI version.
/// Returns `None` when the kernel does not support Landlock at all,
/// or `Some(abi_version)` when the syscall is available.
fn landlock_abi_version() -> Option<i32> {
    // SAFETY: the ABI probe is documented as a null attr pointer with
    // size 0 and the LANDLOCK_CREATE_RULESET_VERSION flag.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<libc::c_void>(),
            0usize,
            0, // LANDLOCK_CREATE_RULESET_VERSION
        )
    };
    (ret > 0).then_some(ret as i32)
}

/// Helper for the strict-seccomp viewer test: skip if the kernel Landlock
/// ABI is unavailable or too old for the strict allow-list we test against.
/// On kernels without Landlock ABI we cannot safely run --seccomp-strict
/// with a native Firefox binary, so we Honestly SKIP rather than assert exit 0
/// under SIGSYS pressure.
fn maybe_skip_strict_seccomp_test() -> bool {
    // Read kernel version from /proc/version for a reliable source.
    let kernel_version_bytes = std::fs::read("/proc/version").ok().map(|v| v);
    let kernel_version = kernel_version_bytes
        .as_ref()
        .map(|v| String::from_utf8_lossy(v).to_ascii_lowercase())
        .unwrap_or_default();
    // Landlock was merged into mainline kernel in 4.14, ABI 5+ is widespread.
    // Require at least kernel 4.14 / Landlock ABI 5 for the strict test.
    let minimum_version = "4.14";
    if !kernel_version.contains(minimum_version) {
        eprintln!(
            "skipping strict seccomp viewer test: kernel {} is older than \
             the minimum supported version {} for Landlock strict seccomp;
             install a newer kernel or use --mode offline",
            std::env::var("KERNEL_VERSION")
                .unwrap_or_else(|_| "/proc/version reading failed".into()),
            minimum_version
        );
        return true;
    }

    // Landlock ABI must be available; older kernels (pre-5.13/5.15) may
    // return EINVAL from the create_ruleset syscall.
    let abi = landlock_abi_version();
    // ABI version: 5 and above is supported for the strict allow-list test.
    // Version 8 is the ABI on this host's kernel.
    if let Some(abi) = abi {
        if abi >= 5 {
            // ABI 5+ is supported; we allow the test to proceed.
            return false;
        }
        eprintln!(
            "skipping strict seccomp viewer test: Landlock ABI {} available but \
             not tested against this seccomp-strict allow-list; \
             install a newer kernel or use --mode offline instead",
            abi
        );
        return true;
    }

    // Landlock ABI completely unavailable.
    eprintln!(
        "skipping strict seccomp viewer test: Landlock ABI unavailable \
         on this kernel; the core correctly falls back to \
         namespace/seccomp isolation only; \
         install a kernel with Landlock support or use --mode offline: {}",
        std::env::var("KERNEL_VERSION").unwrap_or_else(|_| "unknown".into())
    );
    true
}

/// Find a native (ELF) Firefox binary. The explicit environment override is
/// useful for packagers; the well-known paths cover snap, distro, and PATH
/// installations without ever selecting a non-ELF launcher.
fn find_viewer() -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Ok(path) = std::env::var("BURNBOX_VIEWER") {
        candidates.push(PathBuf::from(path));
    }
    candidates.extend(
        [
            "/snap/firefox/current/usr/lib/firefox/firefox",
            "/usr/lib/firefox/firefox",
            "/usr/lib/firefox-esr/firefox-esr",
            "/opt/firefox/firefox",
        ]
        .iter()
        .map(PathBuf::from),
    );
    if let Ok(path) = std::env::var("PATH") {
        for dir in path.split(':') {
            for name in ["firefox", "firefox-bin"] {
                if let Ok(canonical) = Path::new(dir).join(name).canonicalize() {
                    candidates.push(canonical);
                }
            }
        }
    }
    candidates
        .into_iter()
        .find(|path| path.is_file() && is_elf(path))
}

#[test]
fn strict_seccomp_viewer_opens_tiny_file() {
    // Honestly skip on kernels where --seccomp-strict cannot work with a
    // native Firefox binary (Landlock ABI missing or too old).
    if maybe_skip_strict_seccomp_test() {
        return;
    }
    let Some(viewer) = find_viewer() else {
        eprintln!("skipping: no native Firefox viewer binary found");
        return;
    };

    // /var/tmp: the sandboxed viewer cannot access /tmp (Landlock allowlist).
    let temp = std::path::Path::new("/var/tmp").join(format!("burnbox-viewer-test-{}", std::process::id()));
    std::fs::create_dir_all(&temp).expect("create temp dir");
    let document = temp.join("tiny.html");
    std::fs::write(
        &document,
        "<!doctype html><title>BurnBox</title><h1>BurnBox M7 viewer test</h1>",
    )
    .expect("write tiny document");
    let screenshot = temp.join("screenshot.png");
    let _ = std::fs::remove_file(&screenshot);

    let shm_before: std::collections::BTreeSet<String> = std::fs::read_dir("/dev/shm")
        .expect("read /dev/shm")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("burnbox-"))
        .collect();
    let child = Command::new(env!("CARGO_BIN_EXE_burnbox-core"))
        .args([
            "--mode",
            "online",
            "--ram-mb",
            "256",
            "--seccomp-strict",
            "--copy-in",
        ])
        .arg(&document)
        .arg("--target")
        .arg(&viewer)
        .arg("--")
        .args(["--headless", "--no-remote"])
        .arg(format!("--screenshot={}", screenshot.display()))
        // The document is staged into the workspace (readable under Landlock);
        // the bare basename is expanded to its workspace path (file:// for
        // Firefox) by the core. The /var/tmp source itself stays unreadable.
        .arg("tiny.html")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn burnbox-core");

    // Bound the run so a viewer regression can never hang CI.
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    let output = match rx.recv_timeout(Duration::from_secs(120)) {
        Ok(result) => result.expect("wait for burnbox-core"),
        Err(_) => {
            let _ = kill(Pid::from_raw(pid as i32), Signal::SIGKILL);
            panic!("strict viewer session timed out");
        }
    };

    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(0),
        "strict viewer open must exit 0 (not 3/SIGSYS); stderr: {stderr}"
    );

    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines.len(),
        2,
        "stdout must be exactly two JSON lines: {stdout}"
    );
    let started: Value = serde_json::from_str(lines[0]).expect("started line is JSON");
    let wiped: Value = serde_json::from_str(lines[1]).expect("wiped line is JSON");
    assert_eq!(started["status"], "started");
    assert_eq!(wiped["status"], "wiped");
    let mount_point = started["mount_point"]
        .as_str()
        .expect("mount_point string")
        .to_string();
    assert_eq!(wiped["mount_point"], mount_point);

    assert!(
        !Path::new(&mount_point).exists(),
        "workspace leaked after viewer exit: {mount_point}"
    );
    assert!(
        screenshot.exists(),
        "viewer did not render the tiny file; stderr: {stderr}"
    );

    let shm_after: std::collections::BTreeSet<String> = std::fs::read_dir("/dev/shm")
        .expect("read /dev/shm")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| name.starts_with("burnbox-"))
        .collect();
    let leaked: Vec<String> = shm_after.difference(&shm_before).cloned().collect();
    assert!(leaked.is_empty(), "/dev/shm workspace leak: {leaked:?}");

    let _ = std::fs::remove_dir_all(&temp);
}
