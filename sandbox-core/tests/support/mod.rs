#![allow(dead_code)]

use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::Duration;

static NEXT_DIR: AtomicU32 = AtomicU32::new(0);

pub const SYSCALL_PROBE_C: &str = r#"
#include <errno.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <unistd.h>

int main(int argc, char **argv) {
    if (argc != 2) {
        return 2;
    }
    long nr = strtol(argv[1], 0, 10);
    errno = 0;
    long ret = syscall(nr, 0L, 0L, 0L, 0L, 0L, 0L);
    printf("SYSCALL_RET %ld ERRNO %d\n", ret, errno);
    return 0;
}
"#;

pub const MOUNT_DENY_C: &str = r#"
#define _GNU_SOURCE
#include <errno.h>
#include <sys/mount.h>

int mount(const char *source, const char *target, const char *fstype,
          unsigned long flags, const void *data) {
    (void)source;
    (void)target;
    (void)fstype;
    (void)flags;
    (void)data;
    errno = EACCES;
    return -1;
}
"#;

pub fn temp_dir(name: &str) -> PathBuf {
    let path = Path::new("/var/tmp").join(format!(
        "burnbox-test-{name}-{}-{}",
        std::process::id(),
        NEXT_DIR.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = fs::remove_dir_all(&path);
    fs::create_dir_all(&path).expect("create test temp dir");
    path
}

pub fn core_command() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_burnbox-core"));
    command.env_remove("BURNBOX_SECCOMP_DIAG");
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    command
}

pub fn find_on_path(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|candidate| candidate.is_file())
}

pub fn compile_c(name: &str, source: &str, shared: bool) -> Option<PathBuf> {
    let Some(cc) = find_on_path("cc") else {
        eprintln!("skipping: cc not found; cannot compile {name}");
        return None;
    };
    let dir = temp_dir(name);
    let source_path = dir.join(format!("{name}.c"));
    let output = dir.join(if shared {
        format!("lib{name}.so")
    } else {
        name.to_string()
    });
    fs::write(&source_path, source).expect("write C source");
    let mut args = vec!["-O2".to_string()];
    if shared {
        args.push("-shared".to_string());
        args.push("-fPIC".to_string());
    }
    args.push("-o".to_string());
    args.push(output.display().to_string());
    args.push(source_path.display().to_string());
    let status = Command::new(cc).args(&args).status().expect("run cc");
    if !status.success() {
        eprintln!("skipping: cc failed to compile {name}");
        return None;
    }
    Some(output)
}

pub fn run_with_timeout(child: Child, seconds: u64) -> Output {
    let pid = child.id();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(child.wait_with_output());
    });
    match rx.recv_timeout(Duration::from_secs(seconds)) {
        Ok(result) => result.expect("wait for burnbox-core"),
        Err(_) => {
            let _ = nix::sys::signal::kill(
                nix::unistd::Pid::from_raw(pid as i32),
                nix::sys::signal::Signal::SIGKILL,
            );
            panic!("burnbox-core timed out after {seconds}s");
        }
    }
}

pub fn status_lines(output: &Output) -> (Value, Value) {
    let stdout = String::from_utf8_lossy(&output.stdout);
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines.len(), 2, "stdout must be two JSON lines: {stdout}");
    let started: Value = serde_json::from_str(lines[0]).expect("started JSON");
    let wiped: Value = serde_json::from_str(lines[1]).expect("wiped JSON");
    assert_eq!(started["status"], "started");
    assert_eq!(wiped["status"], "wiped");
    assert_eq!(started["pid"], wiped["pid"]);
    assert_eq!(started["mount_point"], wiped["mount_point"]);
    (started, wiped)
}

pub fn workspace_from_started(started: &Value) -> String {
    started["mount_point"]
        .as_str()
        .expect("mount_point string")
        .to_string()
}
