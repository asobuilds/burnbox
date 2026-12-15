#[path = "support/mod.rs"]
mod support;

use nix::libc;
use std::fs;
use std::path::Path;

const REQUIRED: &[(&str, libc::c_long, libc::c_long)] = &[
    ("mount", 165, 40),
    ("umount2", 166, 39),
    ("bpf", 321, 280),
    ("ptrace", 101, 117),
    ("io_uring_setup", 425, 425),
    ("io_uring_enter", 426, 426),
    ("io_uring_register", 427, 427),
];

fn host_number(name: &str) -> libc::c_long {
    match name {
        "mount" => libc::SYS_mount,
        "umount2" => libc::SYS_umount2,
        "bpf" => libc::SYS_bpf,
        "ptrace" => libc::SYS_ptrace,
        "io_uring_setup" => libc::SYS_io_uring_setup,
        "io_uring_enter" => libc::SYS_io_uring_enter,
        "io_uring_register" => libc::SYS_io_uring_register,
        _ => panic!("unknown syscall {name}"),
    }
}

fn host_required_numbers() -> Vec<(&'static str, libc::c_long)> {
    #[cfg(target_arch = "x86_64")]
    {
        REQUIRED
            .iter()
            .map(|(name, x86_64, _)| (*name, *x86_64))
            .collect()
    }
    #[cfg(target_arch = "aarch64")]
    {
        REQUIRED
            .iter()
            .map(|(name, _, aarch64)| (*name, *aarch64))
            .collect()
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        Vec::new()
    }
}

fn run_probe(probe: &Path, number: libc::c_long, strict: bool) -> std::process::Output {
    let mut command = support::core_command();
    command.args(["--mode", "offline", "--ram-mb", "16"]);
    if strict {
        command.arg("--seccomp-strict");
    }
    command.args(["--target"]);
    command.arg(probe);
    command.args(["--", &number.to_string()]);
    support::run_with_timeout(command.spawn().expect("spawn burnbox-core"), 30)
}

#[test]
fn required_blocked_syscalls_use_documented_abi_numbers() {
    #[cfg(target_arch = "x86_64")]
    {
        for (name, x86_64, _) in REQUIRED {
            assert_eq!(
                host_number(name),
                *x86_64,
                "{name} does not match x86_64 ABI number"
            );
        }
    }
    #[cfg(target_arch = "aarch64")]
    {
        for (name, _, aarch64) in REQUIRED {
            assert_eq!(
                host_number(name),
                *aarch64,
                "{name} does not match aarch64 ABI number"
            );
        }
    }
    #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
    {
        eprintln!("skipping: host architecture has no required ABI table in this test");
    }
}

#[test]
fn deny_policy_blocks_required_syscalls_with_sigsys() {
    if host_required_numbers().is_empty() {
        eprintln!("skipping: unsupported architecture for syscall probe");
        return;
    }
    let Some(probe) = support::compile_c("syscall_probe", support::SYSCALL_PROBE_C, false) else {
        return;
    };

    for (name, number) in host_required_numbers() {
        let output = run_probe(&probe, number, false);
        let stderr = String::from_utf8_lossy(&output.stderr);
        support::status_lines(&output);
        assert_eq!(output.status.code(), Some(3), "{name} was not blocked: {stderr}");
        assert!(
            !stderr.contains("seccomp filter installation failed"),
            "seccomp filter did not install: {stderr}"
        );
        assert!(
            !stderr.contains("SYSCALL_RET"),
            "{name} returned instead of being killed: {stderr}"
        );
    }

    let _ = fs::remove_dir_all(probe.parent().expect("probe parent"));
}

#[test]
fn strict_policy_kills_unlisted_syscalls() {
    let Some(probe) = support::compile_c("strict_probe", support::SYSCALL_PROBE_C, false) else {
        return;
    };
    let output = run_probe(&probe, 10_000, true);
    let stderr = String::from_utf8_lossy(&output.stderr);
    support::status_lines(&output);

    assert_eq!(output.status.code(), Some(3), "unlisted syscall was not killed: {stderr}");
    assert!(
        stderr.contains("strict seccomp enabled"),
        "strict mode was not requested: {stderr}"
    );
    assert!(
        !stderr.contains("seccomp filter installation failed"),
        "seccomp filter did not install: {stderr}"
    );
    assert!(
        !stderr.contains("SYSCALL_RET"),
        "unlisted syscall returned instead of being killed: {stderr}"
    );
    let _ = fs::remove_dir_all(probe.parent().expect("probe parent"));
}

#[test]
fn default_policy_permits_viewer_safe_basic_syscalls() {
    let Some(probe) = support::compile_c("basic_probe", support::SYSCALL_PROBE_C, false) else {
        return;
    };
    let output = run_probe(&probe, libc::SYS_getpid, false);
    let stderr = String::from_utf8_lossy(&output.stderr);
    support::status_lines(&output);

    assert_eq!(output.status.code(), Some(0), "basic syscall was killed: {stderr}");
    assert!(
        stderr.contains("SYSCALL_RET"),
        "basic syscall did not complete: {stderr}"
    );
    assert!(
        !stderr.contains("seccomp filter installation failed"),
        "seccomp filter did not install: {stderr}"
    );
    let _ = fs::remove_dir_all(probe.parent().expect("probe parent"));
}
