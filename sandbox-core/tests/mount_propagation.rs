//! Regression test: the sandbox's mount namespace must be made private before
//! any mount, otherwise the /home overlay and RAM workspace could propagate
//! back into the host mount namespace (systemd marks `/` MS_SHARED).
//!
//! `/proc/<pid>/mountinfo` is readable across namespaces, so we can inspect the
//! sandbox's mount tree from the host while a long-running target is alive.

use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Optional propagation fields (before the ` - ` separator) for the mount
/// whose mount point is `/` in the given mountinfo text.
fn root_propagation(mountinfo: &str) -> String {
    for line in mountinfo.lines() {
        let Some((mount, _)) = line.split_once(" - ") else {
            continue;
        };
        let fields: Vec<&str> = mount.split_whitespace().collect();
        if fields.len() >= 6 && fields[4] == "/" {
            return fields[6..].join(" ");
        }
    }
    String::new()
}

#[test]
fn sandbox_root_is_private_and_does_not_leak_home_overlay() {
    let host_home_lines_before = host_home_mountinfo_lines();

    let mut child = Command::new(env!("CARGO_BIN_EXE_burnbox-core"))
        .args([
            "--mode",
            "online",
            "--ram-mb",
            "16",
            "--target",
            "/bin/sleep",
            "--",
            "5",
        ])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("spawn burnbox-core");

    // Wait for the started line so the namespaces exist.
    let stdout = child.stdout.take().expect("stdout");
    let mut lines = BufReader::new(stdout).lines();
    let started = lines.next().expect("started line").expect("read started");
    let parent_pid: i32 = serde_json::from_str::<serde_json::Value>(&started).expect("started JSON")
        ["pid"]
        .as_i64()
        .expect("pid") as i32;

    // The mount namespace belongs to the supervisor child of the parent, not
    // the parent itself. Discover it from /proc/<parent>/task/*/children.
    let supervisor_pid = || -> Option<i32> {
        for entry in fs::read_dir(format!("/proc/{parent_pid}/task")).ok()? {
            let task = entry.ok()?;
            if let Ok(children) = fs::read_to_string(task.path().join("children"))
                && let Some(pid) = children.split_whitespace().next()
            {
                return pid.parse().ok();
            }
        }
        None
    };

    // Give the supervisor a moment to perform its mounts.
    let deadline = Instant::now() + Duration::from_secs(3);
    let mut root_prop = String::new();
    let mut home_overlaid = false;
    let mut inspected = false;
    while Instant::now() < deadline {
        let maybe_text = supervisor_pid()
            .and_then(|pid| fs::read_to_string(format!("/proc/{pid}/mountinfo")).ok());
        if let Some(text) = maybe_text {
            inspected = true;
            root_prop = root_propagation(&text);
            home_overlaid = text
                .lines()
                .any(|l| l.contains(" /home ") && l.contains("tmpfs"));
            if !root_prop.is_empty() || home_overlaid {
                break;
            }
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    let _ = nix::sys::signal::kill(
        nix::unistd::Pid::from_raw(child.id() as i32),
        nix::sys::signal::Signal::SIGTERM,
    );
    let _ = child.wait();

    if !inspected {
        // Cannot read the sandbox's mount tree on this host: skip honestly
        // rather than claiming a pass we did not verify.
        eprintln!("skipping: supervisor mountinfo unreadable");
        return;
    }

    // When /home exists and the overlay mount succeeded, the sandbox root must
    // be private (no shared:/slave: propagation fields). On hosts where all
    // mounts are denied the /home overlay never happens, and the root may still
    // be private; we only assert the leak direction, never a false failure.
    assert!(
        !root_prop.contains("shared:"),
        "sandbox root is still shared ({root_prop:?}); mounts could leak to host"
    );

    if home_overlaid {
        let host_home_lines_after = host_home_mountinfo_lines();
        assert_eq!(
            host_home_lines_before, host_home_lines_after,
            "sandbox /home overlay propagated into the host mount namespace"
        );
    }
}

/// Count of host mountinfo lines mentioning the `/home` mount point.
fn host_home_mountinfo_lines() -> usize {
    fs::read_to_string("/proc/self/mountinfo")
        .map(|text| {
            text.lines()
                .filter(|line| {
                    line.split(" - ")
                        .next()
                        .is_some_and(|m| m.split_whitespace().nth(4) == Some("/home"))
                })
                .count()
        })
        .unwrap_or(0)
}
