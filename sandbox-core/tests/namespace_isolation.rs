#[path = "support/mod.rs"]
mod support;

use std::fs;
use std::path::Path;

#[test]
fn home_is_redirected_to_workspace() {
    const SENTINEL: &str = "burnbox-home-canary-4d31";
    let dir = support::temp_dir("home");
    fs::write(dir.join("canary.txt"), SENTINEL).expect("write home canary");

    let script = "echo HOME=$HOME >&2; cat \"$HOME/canary.txt\" 2>/dev/null || echo HOME_CANARY_ABSENT >&2";
    let output = support::run_with_timeout(
        support::core_command()
            .env("HOME", &dir)
            .args([
                "--mode",
                "offline",
                "--ram-mb",
                "16",
                "--target",
                "/bin/sh",
                "--",
                "-c",
                script,
            ])
            .spawn()
            .expect("spawn burnbox-core"),
        30,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (started, _) = support::status_lines(&output);
    let workspace = support::workspace_from_started(&started);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains(&format!("HOME={workspace}")),
        "HOME was not redirected to the workspace: {stderr}"
    );
    assert!(
        stderr.contains("HOME_CANARY_ABSENT"),
        "host HOME canary was readable: {stderr}"
    );
    assert!(!stderr.contains(SENTINEL), "host HOME leaked: {stderr}");
    assert!(!Path::new(&workspace).exists(), "workspace leaked: {workspace}");
    let _ = fs::remove_dir_all(&dir);
}

fn interface_names(section: &str) -> Vec<String> {
    section
        .lines()
        .skip(2)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, _)| name.trim().to_string())
        .filter(|name| !name.is_empty())
        .collect()
}

#[test]
fn offline_network_is_loopback_only() {
    // The target shell reads /proc/net/dev itself (via redirection) rather than
    // spawning `cat`: under Landlock's fallback the /proc/self grant covers the
    // direct target process, not arbitrary children.
    let script = "echo IFACES_BEGIN >&2; while IFS= read -r line; do echo \"$line\" >&2; done < /proc/net/dev; echo IFACES_END >&2";
    let output = support::run_with_timeout(
        support::core_command()
            .args([
                "--mode",
                "offline",
                "--ram-mb",
                "16",
                "--target",
                "/bin/sh",
                "--",
                "-c",
                script,
            ])
            .spawn()
            .expect("spawn burnbox-core"),
        30,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (started, _) = support::status_lines(&output);
    let workspace = support::workspace_from_started(&started);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        !stderr.contains("offline network isolation assertion failed"),
        "offline isolation assertion failed: {stderr}"
    );
    let section = stderr
        .split_once("IFACES_BEGIN")
        .and_then(|(_, rest)| rest.split_once("IFACES_END"))
        .map(|(body, _)| body)
        .expect("target interface listing missing");
    let names = interface_names(section);
    assert!(
        names.iter().any(|name| name == "lo"),
        "interface listing was empty or missing loopback (vacuous pass): {names:?}"
    );
    assert!(
        names.iter().all(|name| name == "lo"),
        "offline sandbox exposed external interfaces: {names:?}"
    );
    assert!(!Path::new(&workspace).exists(), "workspace leaked: {workspace}");
}
