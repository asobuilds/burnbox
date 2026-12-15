//! Scrub invariant across every exit path: normal, viewer failure, timeout and
//! SIGTERM must all leave no `/dev/shm/burnbox-*` workspace behind.

use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::Duration;

fn core(args: &[&str]) -> Child {
    Command::new(env!("CARGO_BIN_EXE_burnbox-core"))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn burnbox-core")
}

/// Read the `started` line and return the workspace path it reports.
fn started_workspace(child: &mut Child) -> String {
    let stdout = child.stdout.take().expect("stdout");
    let line = BufReader::new(stdout)
        .lines()
        .next()
        .expect("started line")
        .expect("read started");
    let status: Value = serde_json::from_str(&line).expect("started JSON");
    assert_eq!(status["status"], "started");
    status["mount_point"]
        .as_str()
        .expect("mount_point")
        .to_string()
}

fn assert_scrubbed(mount: &str) {
    assert!(!Path::new(mount).exists(), "workspace leaked: {mount}");
    assert!(
        mount.starts_with("/dev/shm/burnbox-") || mount.starts_with("/tmp/"),
        "unexpected workspace location: {mount}"
    );
}

#[test]
fn normal_exit_scrubs() {
    let mut child = core(&["--mode", "offline", "--ram-mb", "16", "--target", "/bin/true"]);
    let mount = started_workspace(&mut child);
    let _ = child.wait();
    assert_scrubbed(&mount);
}

#[test]
fn viewer_failure_scrubs() {
    let mut child = core(&["--mode", "offline", "--ram-mb", "16", "--target", "/bin/false"]);
    let mount = started_workspace(&mut child);
    let _ = child.wait();
    assert_scrubbed(&mount);
}

#[test]
fn timeout_scrubs() {
    let mut child = core(&[
        "--mode",
        "offline",
        "--ram-mb",
        "16",
        "--timeout",
        "1",
        "--target",
        "/bin/sleep",
        "--",
        "10",
    ]);
    let mount = started_workspace(&mut child);
    let _ = child.wait();
    assert_scrubbed(&mount);
}

#[test]
fn sigterm_scrubs() {
    let mut child = core(&[
        "--mode",
        "offline",
        "--ram-mb",
        "16",
        "--target",
        "/bin/sleep",
        "--",
        "10",
    ]);
    let mount = started_workspace(&mut child);
    std::thread::sleep(Duration::from_millis(1500));
    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.id() as i32),
        nix::sys::signal::Signal::SIGTERM,
    );
    let _ = child.wait();
    assert_scrubbed(&mount);
}
