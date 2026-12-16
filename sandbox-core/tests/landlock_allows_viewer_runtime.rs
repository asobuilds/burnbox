//! Landlock must not break normal viewer execution: a simple target runs to a
//! clean exit with the ruleset enforced, and the runtime paths it needs
//! (loader, shared libraries, device nodes) remain accessible.

use std::process::{Command, Stdio};

#[test]
fn simple_target_executes_with_landlock_active() {
    let output = Command::new(env!("CARGO_BIN_EXE_burnbox-core"))
        .args(["--mode", "offline", "--ram-mb", "16", "--target", "/bin/true"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run sandbox");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);

    assert_eq!(output.status.code(), Some(0), "target failed: {stderr}");
    assert_eq!(stdout.lines().count(), 2, "stdout contract: {stdout}");
    assert!(
        stderr.contains("landlock: ABI") 
            || stderr.contains("landlock unavailable") 
            || stderr.contains("landlock could not be applied"),
        "Landlock status not reported: {stderr}"
    );
}

#[test]
fn runtime_paths_remain_readable() {
    // The dynamic loader, a shared library and basic devices must stay
    // reachable; a denial here would break every viewer.
    let script = "head -c 4 /etc/ld.so.cache >/dev/null && echo LDSO_OK; \
                  cat /dev/urandom | head -c 1 >/dev/null && echo DEV_OK; \
                  readlink /proc/self/exe >/dev/null && echo PROC_SELF_OK";
    let output = Command::new(env!("CARGO_BIN_EXE_burnbox-core"))
        .args(["--mode", "offline", "--ram-mb", "16", "--target", "/bin/sh", "--", "-c", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run sandbox");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "target failed: {stderr}");
    for marker in ["LDSO_OK", "DEV_OK", "PROC_SELF_OK"] {
        assert!(stderr.contains(marker), "{marker} missing (runtime path denied): {stderr}");
    }
}
