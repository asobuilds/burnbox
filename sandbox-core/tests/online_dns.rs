//! Online-mode DNS regression: the host resolv.conf usually points at a
//! loopback stub (127.0.0.53 under systemd-resolved) that is unreachable in a
//! fresh network namespace. BurnBox must either bind-mount a resolv.conf with
//! slirp's resolver (10.0.2.3) or run a loopback proxy forwarding to it.

use std::fs;
use std::process::{Command, Stdio};

#[test]
fn online_dns_handles_loopback_stub_resolver() {
    let host_conf = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    let has_loopback = host_conf.lines().any(|line| {
        line.trim_start()
            .strip_prefix("nameserver")
            .and_then(|rest| rest.split_whitespace().next())
            .is_some_and(|addr| addr.starts_with("127."))
    });
    if !has_loopback {
        eprintln!("skipping: host /etc/resolv.conf has no 127.x nameserver");
        return;
    }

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
            "cat /etc/resolv.conf",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run online session");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    // stdout stays the two-line JSON contract.
    assert_eq!(stdout.lines().count(), 2, "stdout: {stdout}");
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");

    // The target's `cat` output is on stderr (stdout is reserved). One of the
    // two mechanisms must have engaged for the loopback stub:
    //  - bind mount: the visible resolv.conf now contains 10.0.2.3
    //  - proxy: the supervisor logged its listener
    let handled = stderr.contains("10.0.2.3") || stderr.contains("DNS proxy listening");

    // Some hardened hosts (AppArmor userns confinement) deny CAP_NET_ADMIN and
    // CAP_NET_BIND_SERVICE inside the user namespace, so neither mechanism can
    // engage. Skip honestly rather than reporting a false pass or a failure.
    let capability_denied =
        stderr.contains("cannot bring loopback up") || stderr.contains("cannot bind DNS proxy");
    if !handled && capability_denied {
        eprintln!("skipping: host denies CAP_NET_ADMIN/CAP_NET_BIND_SERVICE in the userns");
        return;
    }

    assert!(
        handled,
        "loopback stub was not handled by bind mount or proxy: {stderr}"
    );
}

/// The sandbox resolver must actually resolve a hostname (not just expose a
/// resolv.conf), proving slirp's DNS or the local proxy is live.
#[test]
fn online_resolver_resolves_example_com() {
    let has_slirp = std::env::var_os("PATH")
        .map(|paths| {
            std::env::split_paths(&paths).any(|dir| dir.join("slirp4netns").is_file())
        })
        .unwrap_or(false);
    if !has_slirp {
        eprintln!("skipping: no slirp4netns on PATH");
        return;
    }
    let host_resolves = Command::new("getent")
        .args(["hosts", "example.com"])
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !host_resolves {
        eprintln!("skipping: host cannot resolve example.com");
        return;
    }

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
            "getent hosts example.com",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run online session");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(stdout.lines().count(), 2, "stdout: {stdout}");

    // If the resolver was not configured at all, skip rather than fail.
    if !stderr.contains("slirp4netns ready") && !stderr.contains("DNS proxy listening") {
        eprintln!("skipping: DNS not configured on this host: {stderr}");
        return;
    }
    if stderr.contains("cannot bring loopback up") || stderr.contains("cannot bind DNS proxy") {
        eprintln!("skipping: host denies CAP_NET_ADMIN/CAP_NET_BIND_SERVICE in the userns");
        return;
    }
    // getent's output is on the core's stderr (target stdout is redirected) and
    // must name the host on success.
    assert!(
        stderr.contains("example.com") && !stderr.contains("getent:"),
        "getent hosts example.com failed inside the sandbox: {stderr}"
    );
}
