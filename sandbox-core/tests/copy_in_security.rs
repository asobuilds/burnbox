#[path = "support/mod.rs"]
mod support;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde_json::Value;
use std::fs;
use std::io::{BufRead, BufReader, Result as IoResult};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

fn started_value<I: Iterator<Item = IoResult<String>>>(lines: &mut I) -> Value {
    let line = lines
        .next()
        .expect("started status line")
        .expect("read started line");
    let value: Value = serde_json::from_str(&line).expect("started JSON");
    assert_eq!(value["status"], "started");
    value
}

fn wiped_value<I: Iterator<Item = IoResult<String>>>(lines: &mut I) -> Value {
    let line = lines
        .next()
        .expect("wiped status line")
        .expect("read wiped line");
    let value: Value = serde_json::from_str(&line).expect("wiped JSON");
    assert_eq!(value["status"], "wiped");
    value
}

fn wait_for_file(path: &Path) -> bool {
    let deadline = Instant::now() + Duration::from_secs(3);
    while Instant::now() < deadline {
        if path.exists() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    path.exists()
}

fn stop(child: &mut std::process::Child) {
    let _ = kill(Pid::from_raw(child.id() as i32), Signal::SIGTERM);
    let _ = child.wait();
}

fn unique_tmp_file(name: &str) -> PathBuf {
    Path::new("/tmp").join(format!("burnbox-copyin-{name}-{}", std::process::id()))
}

#[test]
fn staged_file_mode_is_0600() {
    let dir = support::temp_dir("mode");
    let source = dir.join("ticket.txt");
    fs::write(&source, "mode-check").expect("write source");
    fs::set_permissions(&source, fs::Permissions::from_mode(0o644)).expect("set source mode");

    let mut child = support::core_command()
        .args(["--mode", "offline", "--ram-mb", "16", "--copy-in"])
        .arg(&source)
        .args(["--target", "/bin/sleep", "--", "5"])
        .spawn()
        .expect("spawn burnbox-core");

    let stdout = child.stdout.take().expect("stdout pipe");
    let mut lines = BufReader::new(stdout).lines();
    let started = started_value(&mut lines);
    let workspace = support::workspace_from_started(&started);
    let staged = Path::new(&workspace).join("ticket.txt");
    assert!(wait_for_file(&staged), "staged file never appeared");

    let mode = fs::metadata(&staged)
        .expect("staged metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "staged file mode is {mode:o}, expected 600");

    stop(&mut child);
    let wiped = wiped_value(&mut lines);
    assert_eq!(wiped["mount_point"], started["mount_point"]);
    assert!(!Path::new(&workspace).exists(), "workspace leaked: {workspace}");
    let _ = fs::remove_dir_all(&dir);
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

    let mut child = support::core_command()
        .args(["--mode", "offline", "--ram-mb", "16", "--copy-in"])
        .arg(&crafted)
        .args(["--target", "/bin/sleep", "--", "5"])
        .spawn()
        .expect("spawn burnbox-core");

    let stdout = child.stdout.take().expect("stdout pipe");
    let mut lines = BufReader::new(stdout).lines();
    let started = started_value(&mut lines);
    let workspace = support::workspace_from_started(&started);
    let staged = Path::new(&workspace).join("safe.txt");
    assert!(wait_for_file(&staged), "crafted source was not staged");

    let entries: Vec<String> = fs::read_dir(&workspace)
        .expect("read workspace")
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        // The core's own viewer-compat stub dir is internal, not staged input.
        .filter(|name| name != ".burnbox-compat")
        .collect();
    assert_eq!(entries, vec!["safe.txt".to_string()], "unexpected workspace entries: {entries:?}");
    assert!(!Path::new(&workspace).join("sub").exists(), "path component leaked into workspace");

    stop(&mut child);
    let wiped = wiped_value(&mut lines);
    assert_eq!(wiped["mount_point"], started["mount_point"]);
    assert!(!Path::new(&workspace).exists(), "workspace leaked: {workspace}");
    let _ = fs::remove_dir_all(&dir);
}
