#[path = "support/mod.rs"]
mod support;

use std::fs;
use std::path::Path;

#[test]
fn forced_shm_fallback_scrubs_workspace() {
    let Some(mount_denier) = support::compile_c("mount_deny", support::MOUNT_DENY_C, true) else {
        return;
    };

    let child = support::core_command()
        .env("LD_PRELOAD", &mount_denier)
        .args([
            "--mode",
            "offline",
            "--ram-mb",
            "16",
            "--target",
            "/bin/sh",
            "--",
            "-c",
            "echo FALLBACK_TARGET_OK >&2",
        ])
        .spawn()
        .expect("spawn burnbox-core");
    let output = support::run_with_timeout(child, 30);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let (started, _) = support::status_lines(&output);
    let workspace = support::workspace_from_started(&started);

    assert_eq!(output.status.code(), Some(0), "stderr: {stderr}");
    assert!(
        workspace.starts_with("/dev/shm/burnbox-"),
        "fallback must use /dev/shm: {workspace}"
    );
    assert!(
        stderr.contains("mount propagation could not be made private (host policy); relying on /dev/shm fallback"),
        "missing propagation fallback warning: {stderr}"
    );
    assert!(
        stderr.contains("tmpfs mount denied by host policy; using /dev/shm RAM workspace fallback"),
        "missing RAM fallback warning: {stderr}"
    );
    assert!(
        stderr.contains("FALLBACK_TARGET_OK"),
        "target did not run in fallback mode: {stderr}"
    );
    assert!(
        !stderr.contains("cleanup failed") && !stderr.contains("cannot scrub RAM workspace"),
        "fallback cleanup reported failure: {stderr}"
    );
    assert!(
        !Path::new(&workspace).exists(),
        "forced /dev/shm fallback leaked workspace: {workspace}"
    );

    let _ = fs::remove_dir_all(
        mount_denier
            .parent()
            .expect("compiled helper parent"),
    );
}
