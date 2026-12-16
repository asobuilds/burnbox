//! Landlock must deny host paths outside its allowlist even when the mount
//! fallback (/dev/shm) leaves the host filesystem visible.
//!
//! Honest SKIP when the running kernel has no Landlock: the negative assertion
//! would be meaningless (and would fail) without a kernel boundary.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const SENTINEL: &str = "burnbox-landlock-host-secret-3c9f";

fn secret_path() -> PathBuf {
    // /var/tmp is never overlaid by the sandbox, so a denial can only come
    // from Landlock - not from a hidden mount.
    Path::new("/var/tmp").join(format!("burnbox-ll-secret-{}", std::process::id()))
}

#[test]
fn host_secret_outside_workspace_is_not_readable() {
    let secret = secret_path();
    fs::write(&secret, SENTINEL).expect("write host secret");

    let script = format!(
        "echo MARKER_RAN; cat {} 2>&1; echo LIST_BEGIN; ls /home 2>&1 | head -3; echo LIST_END",
        secret.display()
    );
    let output = Command::new(env!("CARGO_BIN_EXE_burnbox-core"))
        .args(["--mode", "offline", "--ram-mb", "16", "--target", "/bin/sh", "--", "-c"])
        .arg(&script)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run sandbox");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let _ = fs::remove_file(&secret);

    if !stderr.contains("landlock: ABI") {
        // Unsupported or denied by the host LSM: the core must warn clearly
        // and keep running with namespace/seccomp isolation.
        assert!(
            stderr.contains("landlock unavailable") || stderr.contains("landlock could not be applied"),
            "Landlock is neither active nor honestly reported: {stderr}"
        );
        let _ = support_lines(&output);
        eprintln!("skipping: Landlock not enforced on this host");
        return;
    }

    let _ = support_lines(&output);
    assert!(stderr.contains("MARKER_RAN"), "target did not run: {stderr}");
    assert!(
        !stderr.contains(SENTINEL),
        "host secret outside the workspace leaked: {stderr}"
    );
    assert!(
        stderr.contains("Permission denied"),
        "expected an explicit denial for the host secret: {stderr}"
    );
}

/// Assert the two-line JSON contract and return the parsed mount point.
fn support_lines(output: &std::process::Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "stdout must be two JSON lines: {stdout}");
    assert!(lines[0].contains("\"status\": \"started\""));
    assert!(lines[1].contains("\"status\": \"wiped\""));
    lines[1].to_string()
}
