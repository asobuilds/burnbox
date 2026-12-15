#[path = "support/mod.rs"]
mod support;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::Value;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::thread;
use std::time::Duration;

fn assert_signal_scrubs(signal: Signal) {
    let mut child = support::core_command()
        .args([
            "--mode",
            "offline",
            "--ram-mb",
            "16",
            "--target",
            "/bin/sleep",
            "--",
            "30",
        ])
        .spawn()
        .expect("spawn burnbox-core");

    let stdout = child.stdout.take().expect("stdout pipe");
    let mut lines = BufReader::new(stdout).lines();
    let started: Value = serde_json::from_str(
        &lines
            .next()
            .expect("started status line")
            .expect("read started line"),
    )
    .expect("started JSON");
    assert_eq!(started["status"], "started");
    let workspace = support::workspace_from_started(&started);
    assert!(Path::new(&workspace).exists(), "workspace missing while session runs");

    thread::sleep(Duration::from_millis(200));
    assert!(
        child.try_wait().expect("try_wait").is_none(),
        "target exited before the test signal was sent"
    );
    kill(Pid::from_raw(child.id() as i32), signal).expect("send signal");

    let status = child.wait().expect("wait for burnbox-core");
    assert_eq!(status.code(), Some(1), "interrupted session must exit 1");

    let wiped: Value = serde_json::from_str(
        &lines
            .next()
            .expect("wiped status line")
            .expect("read wiped line"),
    )
    .expect("wiped JSON");
    assert_eq!(wiped["status"], "wiped");
    assert_eq!(wiped["mount_point"], started["mount_point"]);
    assert!(
        !Path::new(&workspace).exists(),
        "{signal:?} left workspace behind: {workspace}"
    );
}

#[test]
fn sigint_scrubs_workspace() {
    assert_signal_scrubs(Signal::SIGINT);
}

#[test]
fn sighup_scrubs_workspace() {
    assert_signal_scrubs(Signal::SIGHUP);
}

#[test]
fn sigpipe_scrubs_workspace() {
    assert_signal_scrubs(Signal::SIGPIPE);
}
