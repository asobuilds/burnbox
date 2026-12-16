//! Landlock must keep the RAM workspace fully usable: staged `--copy-in`
//! files are readable and the target can create, write and remove files there.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

const CONTENT: &str = "burnbox-landlock-workspace-canary-77aa";

fn temp_dir(name: &str) -> PathBuf {
    let path = Path::new("/var/tmp").join(format!(
        "burnbox-landlock-{name}-{}",
        std::process::id()
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("create temp dir");
    path
}

#[test]
fn staged_workspace_file_is_readable_and_writable() {
    let dir = temp_dir("ws");
    let staged = dir.join("ticket.txt");
    fs::write(&staged, CONTENT).expect("write staged file");

    let script = "cat ticket.txt; \
                  echo made-in-workspace > new.txt && cat new.txt; \
                  mkdir sub && echo nested > sub/x.txt && cat sub/x.txt && rm sub/x.txt && rmdir sub && echo RM_OK";
    let output = Command::new(env!("CARGO_BIN_EXE_burnbox-core"))
        .args(["--mode", "offline", "--ram-mb", "16", "--copy-in"])
        .arg(&staged)
        .args(["--target", "/bin/sh", "--", "-c", script])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("run sandbox");
    let stderr = String::from_utf8_lossy(&output.stderr);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let _ = fs::remove_dir_all(&dir);

    assert_eq!(output.status.code(), Some(0), "session failed: {stderr}");
    assert_eq!(stdout.lines().count(), 2, "stdout contract: {stdout}");
    assert!(stderr.contains(CONTENT), "staged file unreadable: {stderr}");
    assert!(stderr.contains("made-in-workspace"), "workspace write failed: {stderr}");
    assert!(stderr.contains("nested"), "workspace subdir write failed: {stderr}");
    assert!(stderr.contains("RM_OK"), "workspace remove failed: {stderr}");
}
