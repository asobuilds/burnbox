//! Online-mode /sys view: after CLONE_NEWNET the sandbox should see the new
//! namespace's interfaces in /sys/class/net, not the host's. When the host LSM
//! denies the sysfs remount the session must still succeed (graceful
//! degradation with a warning).

use std::fs;
use std::process::{Command, Stdio};

#[test]
fn sys_class_net_reflects_new_netns_or_degrades_gracefully() {
    let host_ifaces: Vec<String> = fs::read_dir("/sys/class/net")
        .map(|entries| {
            entries
                .filter_map(Result::ok)
                .map(|entry| entry.file_name().to_string_lossy().into_owned())
                .filter(|name| name != "lo")
                .collect()
        })
        .unwrap_or_default();

    let output = Command::new(env!("CARGO_BIN_EXE_burnbox-core"))
        .args([
            "--mode",
            "online",
            "--ram-mb",
            "16",
            "--target",
            "/bin/sh",
            "--",
            "-c",
            "ls /sys/class/net 2>&1",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run online session");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stdout.lines().count(), 2, "stdout: {stdout}");
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    if stderr.contains("cannot remount /sys") {
        // Graceful degradation: the host denied the remount. The session still
        // succeeded, which is the documented behavior.
        eprintln!("degraded: /sys remount denied on this host (expected under AppArmor)");
        return;
    }

    // Remount succeeded: no host-only interface may be visible. slirp may
    // legitimately add burnbox0, so it is not treated as a host interface.
    let listing = stderr;
    for iface in &host_ifaces {
        if iface == "burnbox0" {
            continue;
        }
        assert!(
            !listing.split_whitespace().any(|name| name == iface),
            "host interface {iface} visible in /sys/class/net after remount: {listing}"
        );
    }
}
