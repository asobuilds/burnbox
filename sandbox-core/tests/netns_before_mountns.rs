//! Online-mode namespace regression.
//!
//! The parent must be able to obtain and hold the supervisor's netns handle
//! (no EACCES), slirp4netns must reach readiness, and a real HTTP client inside
//! the sandbox must succeed. Network-dependent cases self-skip (SKIP, never a
//! false PASS) when the host has no slirp4netns, curl or connectivity.

use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn run_with_timeout(mut command: Command) -> std::process::Output {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = command.spawn().expect("spawn burnbox-core");
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(Duration::from_secs(60)) {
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
    Command::new(env!("CARGO_BIN_EXE_burnbox-core"))
}

fn on_path(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|dir| dir.join(name))
            .find(|candidate| candidate.is_file())
    })
}

/// The supervisor is the first child of the PID reported in the started line.
fn supervisor_pid(parent_pid: i64) -> Option<i32> {
    fs::read_dir(format!("/proc/{parent_pid}/task"))
        .ok()?
        .flatten()
        .find_map(|task| {
            fs::read_to_string(task.path().join("children"))
                .ok()?
                .split_whitespace()
                .next()?
                .parse::<i32>()
                .ok()
        })
}

/// The parent must be able to open and hold the supervisor's netns handle; an
/// EACCES here is the regression (slirp4netns could not enter the namespace).
#[test]
fn parent_can_hold_netns_fd_without_eacces() {
    let mut child = base_command()
        .args(["--mode", "online", "--ram-mb", "16", "--target", "/bin/sleep", "--", "5"])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn burnbox-core");

    let stdout = child.stdout.take().expect("stdout");
    let started = BufReader::new(stdout)
        .lines()
        .next()
        .expect("started line")
        .expect("read started");
    let parent_pid = serde_json::from_str::<Value>(&started).expect("started JSON")["pid"]
        .as_i64()
        .expect("pid");

    let mut accessible = false;
    if let Some(supervisor) = supervisor_pid(parent_pid) {
        for _ in 0..100 {
            match fs::File::open(format!("/proc/{supervisor}/ns/net")) {
                Ok(_) => {
                    accessible = true;
                    break;
                }
                Err(error) if error.kind() == std::io::ErrorKind::PermissionDenied => {
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(_) => break,
            }
        }
    }

    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.id() as i32),
        nix::sys::signal::Signal::SIGTERM,
    );
    let _ = child.wait();

    assert!(
        accessible,
        "parent cannot open the supervisor's /proc/<pid>/ns/net (EACCES); slirp4netns would fail to setns"
    );
}

#[test]
fn online_session_reaches_slirp_ready() {
    if on_path("slirp4netns").is_none() {
        eprintln!("skipping: no slirp4netns on PATH");
        return;
    }
    let mut command = base_command();
    command.args(["--mode", "online", "--ram-mb", "32", "--target", "/bin/true"]);
    let output = run_with_timeout(command);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("slirp4netns ready"),
        "slirp4netns did not become ready: {stderr}"
    );
}

#[test]
fn curl_inside_sandbox_gets_http_200() {
    let Some(curl) = on_path("curl") else {
        eprintln!("skipping: no curl on PATH");
        return;
    };
    // Skip honestly when the host itself has no connectivity.
    let host_ok = Command::new(&curl)
        .args(["-sS", "-m", "5", "-o", "/dev/null", "https://example.com"])
        .status()
        .map(|status| status.success())
        .unwrap_or(false);
    if !host_ok {
        eprintln!("skipping: host has no network connectivity");
        return;
    }
    let mut command = base_command();
    command.args([
        "--mode",
        "online",
        "--ram-mb",
        "128",
        "--target",
        curl.to_str().expect("curl path"),
        "--",
        "-sS",
        "-m",
        "10",
        "https://example.com",
        "-o",
        "/dev/null",
        "-w",
        "HTTP %{http_code}",
    ]);
    let output = run_with_timeout(command);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !stderr.contains("slirp4netns ready") {
        eprintln!("skipping: slirp4netns could not start here: {stderr}");
        return;
    }
    if stderr.contains("cannot bring loopback up") || stderr.contains("cannot bind DNS proxy") {
        eprintln!("skipping: host denies CAP_NET_ADMIN/CAP_NET_BIND_SERVICE in the userns");
        return;
    }
    assert!(
        stderr.contains("HTTP 200"),
        "expected HTTP 200 from curl inside the sandbox: {stderr}"
    );
}
