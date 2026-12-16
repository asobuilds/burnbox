//! Fallback behavior when the kernel cannot enforce Landlock: the core must
//! warn explicitly and still run the target under namespace/seccomp isolation.
//!
//! Honest SKIP when this host's kernel *does* support Landlock (the fallback
//! path cannot be exercised then); never a false PASS.

use std::process::{Command, Stdio};

#[test]
fn core_runs_with_warning_when_landlock_unavailable() {
    let output = Command::new(env!("CARGO_BIN_EXE_burnbox-core"))
        .args(["--mode", "offline", "--ram-mb", "16", "--target", "/bin/true"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run sandbox");
    let stderr = String::from_utf8_lossy(&output.stderr);

    if stderr.contains("landlock: ABI") {
        eprintln!("skipping: Landlock is supported on this kernel; the fallback path is not exercised");
        return;
    }
    assert!(
        stderr.contains("landlock unavailable") || stderr.contains("landlock could not be applied"),
        "missing explicit Landlock warning: {stderr}"
    );
    // Existing isolation is intact and the session still succeeds.
    assert_eq!(output.status.code(), Some(0), "core must keep running: {stderr}");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(stdout.lines().count(), 2, "stdout contract: {stdout}");
}
