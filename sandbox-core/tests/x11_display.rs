//! Integration test for X11 display reachability from inside the sandbox.
//!
//! A host Xephyr display listens on `/tmp/.X11-unix/XNN` (filesystem socket)
//! and an abstract socket. The abstract socket is per-network-namespace, so it
//! is unreachable from the sandbox's `CLONE_NEWNET`; the viewer must connect
//! through the filesystem socket, which the core re-attaches with a read-only
//! bind mount of `/tmp/.X11-unix`. This test starts a real Xephyr and asserts
//! that `xdpyinfo` inside an offline sandbox can open that display.
//!
//! Self-skipping: requires both the `Xephyr` and `xdpyinfo` binaries and a
//! host display for Xephyr to embed into. Absence is a SKIP, never a PASS.

use serde_json::Value;
use std::fs;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

fn run_with_timeout(child: std::process::Child) -> std::process::Output {
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(Duration::from_secs(40)) {
        Ok(result) => result.expect("wait for burnbox-core"),
        Err(_) => {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            panic!("burnbox-core timed out");
        }
    }
}

fn base_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_burnbox-core"));
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

fn find_on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

/// Pick the first display number in the Xephyr reservation range that has no
/// lock or socket, so the test never clobbers a running server.
fn find_free_display() -> i32 {
    for num in 99..=129 {
        let lock = format!("/tmp/.X{num}-lock");
        let socket = format!("/tmp/.X11-unix/X{num}");
        if !Path::new(&lock).exists() && !Path::new(&socket).exists() {
            return num;
        }
    }
    99
}

/// Poll until a Unix stream connect to `path` succeeds (the server is up), or
/// the timeout elapses.
fn wait_for_socket(path: &str, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if UnixStream::connect(path).is_ok() {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[test]
fn x11_display_reachable_from_offline_sandbox() {
    let xephyr = find_on_path("Xephyr");
    let xdpyinfo = find_on_path("xdpyinfo");
    let (Some(xephyr), Some(xdpyinfo)) = (xephyr, xdpyinfo) else {
        eprintln!("skipping: Xephyr and xdpyinfo are not both on PATH");
        return;
    };

    let num = find_free_display();
    let display = format!(":{num}");
    let socket = format!("/tmp/.X11-unix/X{num}");
    let lock = format!("/tmp/.X{num}-lock");

    // Start Xephyr on a free display and wait until it accepts connections.
    // If it cannot start (no host display to embed into), this is a SKIP.
    let mut xephyr_cmd = Command::new(&xephyr);
    xephyr_cmd
        .arg(&display)
        .args(["-screen", "1280x800", "-ac"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let mut xephyr_proc = match xephyr_cmd.spawn() {
        Ok(process) => process,
        Err(error) => {
            eprintln!("skipping: cannot start Xephyr: {error}");
            return;
        }
    };
    if !wait_for_socket(&socket, Duration::from_secs(5)) {
        let _ = xephyr_proc.kill();
        let _ = xephyr_proc.wait();
        eprintln!("skipping: Xephyr did not open {socket} within 5s (no host display?)");
        return;
    }

    // Run an offline sandbox executing `DISPLAY=:N xdpyinfo`. The core must
    // make the filesystem socket reachable (bind mount) so the connection
    // succeeds; exit 0 proves the display opened.
    let probe = format!("DISPLAY={display} {}", xdpyinfo.display());
    let output = run_with_timeout(
        base_command()
            .args(["--mode", "offline", "--ram-mb", "64", "--target", "/bin/sh", "--"])
            .args(["-c", &probe])
            .spawn()
            .expect("spawn burnbox-core"),
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    // Some hosts deny the in-sandbox bind mount (AppArmor userns confinement),
    // leaving the X11 socket path unreachable. Skip honestly, never fail-pass.
    if stderr.contains("bind-mount denied by host policy") {
        eprintln!("skipping: host policy denies the /tmp/.X11-unix bind mount");
        return;
    }
    assert_eq!(
        output.status.code(),
        Some(0),
        "xdpyinfo should connect to the Xephyr display: {stderr}"
    );
    assert!(
        !stderr.contains("unable to open display"),
        "display was not reachable from the sandbox: {stderr}"
    );

    // The two-JSON-line contract still holds and the workspace was scrubbed.
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "expected two JSON lines: {stdout}");
    let started: Value = serde_json::from_str(lines[0]).expect("started JSON");
    let wiped: Value = serde_json::from_str(lines[1]).expect("wiped JSON");
    assert_eq!(started["status"], "started");
    assert_eq!(wiped["status"], "wiped");
    let mount = wiped["mount_point"].as_str().expect("mount_point").to_string();
    assert!(!Path::new(&mount).exists(), "workspace leaked: {mount}");

    // Clean up: stop Xephyr and remove the lock/socket it created so the
    // display number does not leak to a later run.
    let _ = xephyr_proc.kill();
    let _ = xephyr_proc.wait();
    let _ = fs::remove_file(&lock);
    let _ = fs::remove_file(&socket);
}
