#[path = "support/mod.rs"]
mod support;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

fn unique_tmp_file(name: &str) -> PathBuf {
    Path::new("/tmp").join(format!("burnbox-copyin-{name}-{}", std::process::id()))
}

/// Staged files land in the RAM workspace. With a working mount the workspace
/// is a private tmpfs inside the sandbox mount namespace, so the host process
/// cannot see it; in the `/dev/shm` fallback the host shares the directory.
/// Either way the *target* sees the workspace at its cwd, so these tests ask
/// the target to report what was staged. That is deterministic and independent
/// of host-side startup timing or mount-mode.
#[test]
fn staged_file_mode_is_0600() {
    let dir = support::temp_dir("mode");
    let source = dir.join("ticket.txt");
    fs::write(&source, "mode-check").expect("write source");
    fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).expect("set source mode");

    let script =
        "echo MODE=$(stat -c %a ticket.txt); echo CONTENT_BEGIN; cat ticket.txt; echo; echo CONTENT_END";
    let output = support::run_with_timeout(
        support::core_command()
            .args(["--mode", "offline", "--ram-mb", "16", "--copy-in"])
            .arg(&source)
            .args(["--target", "/bin/sh", "--", "-c", script])
            .spawn()
            .expect("spawn burnbox-core"),
        30,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (started, _) = support::status_lines(&output);
    let workspace = support::workspace_from_started(&started);
    let _ = fs::remove_dir_all(&dir);

    assert_eq!(output.status.code(), Some(0), "session failed: {stderr}");
    assert!(
        stderr.contains("MODE=600"),
        "staged file is not mode 0600 (workspace {workspace}): {stderr}"
    );
    assert!(
        stderr.contains("mode-check"),
        "staged content missing (workspace {workspace}): {stderr}"
    );
    assert!(
        stderr.contains("CONTENT_END"),
        "target did not finish reporting staged file (workspace {workspace}): {stderr}"
    );
    assert!(!Path::new(&workspace).exists(), "workspace leaked: {workspace}");
}

#[test]
fn host_secret_outside_workspace_cannot_be_read_without_copy_in() {
    const SENTINEL: &str = "burnbox-host-secret-no-copy-in-91ac";
    let secret = unique_tmp_file("host-secret");
    fs::write(&secret, SENTINEL).expect("write host secret");

    let script = format!(
        "cat {} 2>/dev/null || true; echo HOST_SECRET_PROBE_DONE >&2",
        secret.display()
    );
    let output = support::run_with_timeout(
        support::core_command()
            .args(["--mode", "offline", "--ram-mb", "16", "--target", "/bin/sh", "--", "-c"])
            .arg(&script)
            .spawn()
            .expect("spawn burnbox-core"),
        30,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (started, _) = support::status_lines(&output);
    let workspace = support::workspace_from_started(&started);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        stderr.contains("HOST_SECRET_PROBE_DONE"),
        "target never ran the probe: {stderr}"
    );
    if stderr.contains("/tmp overlay denied by host policy")
        || stderr.contains("continuing without /tmp hide")
    {
        eprintln!("skipping: host denied /tmp overlay; host /tmp remains visible in /dev/shm fallback");
        assert!(!Path::new(&workspace).exists(), "workspace leaked: {workspace}");
        let _ = fs::remove_file(&secret);
        return;
    }
    assert!(
        !stderr.contains(SENTINEL),
        "host secret leaked without --copy-in: {stderr}"
    );
    assert!(!Path::new(&workspace).exists(), "workspace leaked: {workspace}");
    let _ = fs::remove_file(&secret);
}

#[test]
fn no_path_traversal_via_crafted_copy_in_filename() {
    const SENTINEL: &str = "burnbox-traversal-safe-a71e";
    let dir = support::temp_dir("traversal");
    let root = dir.join("root");
    let sub = root.join("sub");
    fs::create_dir_all(&sub).expect("create source subdir");
    let source = root.join("safe.txt");
    fs::write(&source, SENTINEL).expect("write source");
    let crafted = root.join("sub").join("..").join("safe.txt");

    // Only the basename is staged; `up` components are stripped. The target
    // reports the workspace listing so the assertion is made where the staged
    // file actually lives (host cannot see the private tmpfs workspace).
    let script = "echo ENTRIES_BEGIN; ls -A; echo ENTRIES_END; \
                  echo SAFE_BEGIN; cat safe.txt; echo; echo SAFE_END";
    let output = support::run_with_timeout(
        support::core_command()
            .args(["--mode", "offline", "--ram-mb", "16", "--copy-in"])
            .arg(&crafted)
            .args(["--target", "/bin/sh", "--", "-c", script])
            .spawn()
            .expect("spawn burnbox-core"),
        30,
    );
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (started, _) = support::status_lines(&output);
    let workspace = support::workspace_from_started(&started);
    let _ = fs::remove_dir_all(&dir);

    assert_eq!(output.status.code(), Some(0), "session failed (workspace {workspace}): {stderr}");

    let listing = stderr
        .split_once("ENTRIES_BEGIN")
        .and_then(|(_, rest)| rest.split_once("ENTRIES_END"))
        .map(|(body, _)| body)
        .unwrap_or_else(|| panic!("target listing missing (workspace {workspace}): {stderr}"));
    let entries: Vec<String> = listing
        .lines()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        // The core's own viewer-compat stub dir is internal, not staged input.
        .filter(|name| *name != ".burnbox-compat")
        .map(str::to_string)
        .collect();
    assert_eq!(
        entries,
        vec!["safe.txt".to_string()],
        "unexpected workspace entries (workspace {workspace}): {entries:?}\n{stderr}"
    );
    assert!(
        !entries.iter().any(|name| name == "sub"),
        "path component leaked into workspace (workspace {workspace}): {entries:?}\n{stderr}"
    );
    assert!(
        stderr.contains(SENTINEL),
        "staged basename has wrong content (workspace {workspace}): {stderr}"
    );
    assert!(!Path::new(&workspace).exists(), "workspace leaked: {workspace}");
}
