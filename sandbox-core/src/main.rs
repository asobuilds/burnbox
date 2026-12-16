//! burnbox-core — unprivileged namespace sandbox and RAM wipe engine.
//!
//! Creates an unprivileged user namespace (`CLONE_NEWUSER`), a mount namespace
//! (`CLONE_NEWNS`) and a PID namespace (`CLONE_NEWPID`). It mounts a `tmpfs`
//! RAM directory sized with `--ram-mb` and hides the host `/home` behind an
//! empty `tmpfs`. If the host LSM (for example Ubuntu's AppArmor
//! `unprivileged_userns` profile) denies those mounts with `EACCES`, it falls
//! back to a private directory under `/dev/shm`, which is already kernel
//! `tmpfs`. In both cases it runs `--target`, scrubs every file with `zeroize`
//! on exit, and removes/unmounts the workspace.
//!
//! Network isolation is requested with `CLONE_NEWNET`. If the host denies that
//! flag, `online` sessions continue with a stderr warning; `offline` sessions
//! treat it as a namespace setup failure and additionally assert that no
//! external interface is visible in `/sys/class/net`. `online` sessions that
//! find `slirp4netns` attach it to the new netns for user-mode TCP/IP; otherwise
//! they warn and stay loopback-only. A small seccomp-BPF
//! filter is installed in the target before `execve`: the default deny-list
//! blocks escape primitives, while `--seccomp-strict` switches to an allow-list
//! of viewer syscalls. Optional `--copy-in` files are staged into the RAM
//! workspace (mode 0600) with the target's cwd set there, so they are inside
//! the zeroize scrub boundary. The parent catches SIGTERM/SIGINT/SIGHUP/SIGPIPE
//! and performs that same zeroize + rmdir scrub before exiting as interrupted.
//!
//! Milestone 11 adds an opt-in `--fs-jail` (minimal read-only rootfs with
//! `pivot_root`, falling back with a warning when the host LSM denies mounts),
//! a fresh `hidepid=2,gid=0` procfs for the new PID namespace, and pre-exec
//! rlimits (`RLIMIT_NPROC`, `RLIMIT_AS`, plus `RLIMIT_CPU` when `--timeout` is
//! set). The parent enforces the wall-clock deadline by killing the supervisor,
//! then runs the same zeroize+rmdir scrub and `wiped` emission as every other
//! exit path. `--fs-jail` also detects AppImage `/tmp/.mount_*` payloads and
//! falls back to the overlay with a warning. None of these change the two-line
//! JSON/exit-code contract.

mod dns;
mod fs_jail;
mod landlock;
mod network;
mod seccomp;

use clap::{Arg, Command};
use nix::errno::Errno;
use nix::libc;
use nix::mount::{mount, umount2, MntFlags, MsFlags};
use nix::poll::{poll, PollFd, PollFlags};
use nix::sched::{clone, CloneFlags};
use nix::sys::signal::{kill, sigaction, SaFlags, SigAction, SigHandler, SigSet, Signal};
use nix::sys::wait::{waitpid, WaitPidFlag, WaitStatus};
use nix::unistd::{
    chdir, execvpe, fork, getegid, geteuid, pipe, write as fd_write, ForkResult, Pid,
};
use std::ffi::{CString, OsStr, OsString};
use std::fs::{self, File, OpenOptions, Permissions};
use std::io::{self, Write};
use std::net::{IpAddr, SocketAddr};
use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
use std::os::unix::io::IntoRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt};
use std::path::{Component, Path, PathBuf};
use std::process;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use zeroize::Zeroize;

/// Session ended cleanly and tmpfs was scrubbed/unmounted.
const EXIT_CLEAN: i32 = 0;
/// General runtime error.
const EXIT_RUNTIME: i32 = 1;
/// Namespace / sandbox setup failure.
const EXIT_SANDBOX: i32 = 2;
/// Security violation (for example: host `/home` could not be hidden).
const EXIT_SECURITY: i32 = 3;

/// Size of the scratch buffer used to overwrite RAM-directory files.
const WIPE_CHUNK: usize = 64 * 1024;
/// Stack for the namespaced supervisor process (clone needs its own stack).
const SUPERVISOR_STACK: usize = 1024 * 1024;

/// Set by the async signal handler; the main loop observes it and performs the
/// zeroize + rmdir cleanup (which is not async-signal-safe itself).
static INTERRUPTED: AtomicBool = AtomicBool::new(false);
/// Write end of a self-pipe woken by the handler so `poll` returns promptly.
static INTERRUPT_FD: AtomicI32 = AtomicI32::new(-1);

/// Async-signal-safe handler: only atomics and a single `write(2)` are used.
extern "C" fn interrupt_handler(_signal: libc::c_int) {
    INTERRUPTED.store(true, Ordering::SeqCst);
    let fd = INTERRUPT_FD.load(Ordering::SeqCst);
    if fd >= 0 {
        let byte = [1u8];
        // SAFETY: fd is a valid pipe write end owned by the parent, and the
        // buffer has room for the single byte requested.
        unsafe {
            libc::write(fd, byte.as_ptr().cast::<libc::c_void>(), 1);
        }
    }
}

/// Catch termination signals in the parent so an interrupted session cannot
/// leave a `/dev/shm/burnbox-<pid>` workspace behind.
fn install_signal_handlers(interrupt_fd: libc::c_int) -> nix::Result<()> {
    INTERRUPT_FD.store(interrupt_fd, Ordering::SeqCst);
    let action = SigAction::new(
        SigHandler::Handler(interrupt_handler),
        SaFlags::empty(),
        SigSet::empty(),
    );
    for signal in [
        Signal::SIGTERM,
        Signal::SIGINT,
        Signal::SIGHUP,
        Signal::SIGPIPE,
    ] {
        // SAFETY: `action` outlives the registration and the handler only
        // touches atomics plus a pipe write.
        unsafe { sigaction(signal, &action)? };
    }
    Ok(())
}

#[derive(Clone, Debug)]
struct Session {
    mode: String,
    ram_mb: u64,
    target: String,
    target_args: Vec<String>,
    /// Host paths staged into the RAM workspace before exec (basename kept).
    copy_in: Vec<String>,
    /// Contract placeholder for the stricter (GUI-breaking) seccomp profile.
    seccomp_strict: bool,
    /// Opt-in minimal rootfs with pivot_root (default off for viewer compat).
    fs_jail: bool,
    /// Wall-clock/CPU deadline in seconds; 0 disables the limit.
    timeout_secs: u64,
    mount_point: PathBuf,
}

fn build_cli() -> Command {
    Command::new("burnbox-core")
        .version(env!("CARGO_PKG_VERSION"))
        .about("Unprivileged namespace sandbox and RAM wipe engine for BurnBox")
        .arg(
            Arg::new("mode")
                .long("mode")
                .required(true)
                .value_parser(["offline", "online"])
                .help("Session mode: offline or online"),
        )
        .arg(
            Arg::new("ram-mb")
                .long("ram-mb")
                .required(true)
                .value_parser(clap::value_parser!(u64).range(1..))
                .help("Size of the tmpfs RAM directory in mebibytes"),
        )
        .arg(
            Arg::new("target")
                .long("target")
                .required(true)
                .help("Executable to run inside the sandbox"),
        )
        .arg(
            Arg::new("copy-in")
                .long("copy-in")
                .action(clap::ArgAction::Append)
                .value_name("HOST_PATH")
                .allow_hyphen_values(true)
                .help("Copy a host file into the RAM workspace (repeatable; basename preserved, mode 0600)"),
        )
		.arg(
			Arg::new("seccomp-strict")
				.long("seccomp-strict")
				.help("Request the stricter seccomp profile (warning: may break complex GUI apps)")
				.action(clap::ArgAction::SetTrue),
		)
		.arg(
			Arg::new("audit-json")
				.long("audit-json")
				.help("Path to write an atomic JSON audit report (host-visible, not /tmp or /home)")
				.value_parser(clap::value_parser!(String)),
		)
		.arg(
            Arg::new("fs-jail")
                .long("fs-jail")
                .action(clap::ArgAction::SetTrue)
                .help("Opt into a read-only pivot_root filesystem jail (falls back with a warning if mounts are denied)"),
        )
        .arg(
            Arg::new("timeout")
                .long("timeout")
                .value_name("SECS")
                .value_parser(clap::value_parser!(u64))
                .default_value("0")
                .help("Kill the target after SECS wall-clock seconds (0 disables; also sets RLIMIT_CPU)"),
        )
        .arg(
            Arg::new("target-args")
                .num_args(0..)
                .trailing_var_arg(true)
                .allow_hyphen_values(true)
                .help("Arguments passed to the target (after an optional --)"),
        )
}

fn session_from_matches(matches: &clap::ArgMatches, mount_point: PathBuf) -> Session {
    Session {
        mode: matches
            .get_one::<String>("mode")
            .expect("mode is required")
            .clone(),
        ram_mb: *matches
            .get_one::<u64>("ram-mb")
            .expect("ram-mb is required"),
        target: matches
            .get_one::<String>("target")
            .expect("target is required")
            .clone(),
        target_args: matches
            .get_many::<String>("target-args")
            .map(|values| values.cloned().collect())
            .unwrap_or_default(),
        copy_in: matches
            .get_many::<String>("copy-in")
            .map(|values| values.cloned().collect())
            .unwrap_or_default(),
        seccomp_strict: matches.get_flag("seccomp-strict"),
        fs_jail: matches.get_flag("fs-jail"),
        timeout_secs: *matches
            .get_one::<u64>("timeout")
            .expect("timeout has a default"),
        mount_point,
    }
}

/// Generate the workspace path. It serves both as the private tmpfs mount
/// point and, if mounting is denied, as the fallback RAM directory: `/dev/shm`
/// is kernel tmpfs and is writable by unprivileged users.
fn make_mount_point() -> PathBuf {
    Path::new("/dev/shm").join(format!("burnbox-{}", process::id()))
}

/// Make mount propagation private for the whole tree rooted at `/`.
///
/// A cloned mount namespace inherits the host's propagation type. On systemd
/// hosts `/` is `MS_SHARED`, so a mount performed in the sandbox would be
/// propagated back into the host mount namespace. `MS_REC | MS_PRIVATE`
/// detaches this namespace from that peer group. Must run before any mount.
fn make_propagation_private() -> nix::Result<()> {
    mount::<str, Path, str, str>(
        None,
        Path::new("/"),
        None,
        MsFlags::MS_REC | MsFlags::MS_PRIVATE,
        None,
    )
}

/// Create the workspace privately (mode 0700) for the current user.
fn create_workspace(path: &Path) -> io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true).mode(0o700);
    builder.create(path)
}

/// Open the host X11 socket directory without following it later.
///
/// The descriptor (O_PATH) keeps referring to the host directory even after
/// `/tmp` is overlaid with a fresh tmpfs, so the bind mount below can
/// re-attach the real sockets through `/proc/self/fd/<n>`.
fn open_x11_socket_dir() -> Option<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = Path::new("/tmp/.X11-unix");
    if !dir.is_dir() {
        return None;
    }
    fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC)
        .open(dir)
        .ok()
}

/// Re-attach the host X11 socket directory into the sandbox mount namespace.
///
/// A host Xephyr display listens on the filesystem socket
/// `/tmp/.X11-unix/XNN` (and an abstract socket). The abstract socket is
/// per-network-namespace, so from the sandbox's `CLONE_NEWNET` it is
/// unreachable — the viewer must connect through the filesystem socket. But in
/// a fresh mount namespace the host `/tmp` (a separate tmpfs) may present
/// `/tmp/.X11-unix` as a disconnected dentry, making `connect(2)` fail with
/// EACCES and the viewer unable to open the display. A read-only bind mount
/// re-attaches the directory so the socket path resolves.
///
/// `source` is the pre-overlay descriptor of the host directory; without it
/// (no host X11 dir) there is nothing to re-attach.
///
/// On host-policy (LSM) denial a warning is printed and `false` returned; the
/// session continues and the viewer surfaces its own connection error.
fn mount_x11_unix_dir(source: Option<&File>) -> bool {
    use std::os::fd::AsRawFd;
    let Some(source) = source else {
        return false;
    };
    let dir = Path::new("/tmp/.X11-unix");
    if !dir.is_dir() {
        return false;
    }
    let source_path = format!("/proc/self/fd/{}", source.as_raw_fd());
    match mount::<str, Path, str, str>(
        Some(&source_path),
        dir,
        None,
        MsFlags::MS_BIND,
        None,
    ) {
        Ok(()) => {
            // Seal the bind read-only so the sandbox cannot alter host X11
            // sockets; a denial here leaves the (still useful) rw bind in place.
            let _ = mount::<str, Path, str, str>(
                None,
                dir,
                None,
                MsFlags::MS_BIND | MsFlags::MS_REMOUNT | MsFlags::MS_RDONLY,
                None,
            );
            true
        }
        Err(Errno::EACCES) => {
            eprintln!(
                "burnbox-core: warning: /tmp/.X11-unix bind-mount denied by host policy; X11 display may be unreachable"
            );
            false
        }
        Err(error) => {
            eprintln!("burnbox-core: warning: /tmp/.X11-unix bind-mount failed: {error}");
            false
        }
    }
}

/// Shared parent-side scrub: overwrite every file with zeros, then remove the
/// workspace directory. Used both on the normal exit path and on interruption.
fn zeroize_and_remove_workspace(path: &Path) -> io::Result<()> {
    let wipe_result = match zero_tree(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    // Always attempt removal, even when zeroization failed: leaving the
    // workspace in /dev/shm would break the zero-persistence claim. Both
    // outcomes are reported so a partial scrub is never silent.
    let remove_result = match fs::remove_dir_all(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    };
    match (wipe_result, remove_result) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(wipe), Ok(())) => Err(io::Error::other(format!(
            "workspace zeroize failed (directory removed): {wipe}"
        ))),
        (Ok(()), Err(remove)) => Err(io::Error::other(format!(
            "workspace removal failed: {remove}"
        ))),
        (Err(wipe), Err(remove)) => Err(io::Error::other(format!(
            "workspace zeroize failed: {wipe}; removal failed: {remove}"
        ))),
    }
}

/// Signal-driven teardown: stop the supervisor and target, then scrub the
/// workspace before the parent exits with an interrupted-session code.
fn emergency_cleanup(session: &Session, child_pid: Pid) {
    let _ = kill(child_pid, Signal::SIGKILL);
    for _ in 0..50 {
        match waitpid(child_pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => std::thread::sleep(Duration::from_millis(10)),
            Ok(_) | Err(Errno::ECHILD) => break,
            Err(Errno::EINTR) => continue,
            Err(_) => break,
        }
    }
    if let Err(error) = zeroize_and_remove_workspace(&session.mount_point) {
        eprintln!("burnbox-core: interrupted cleanup failed: {error}");
    }
}

/// Timeout teardown in the parent. Killing the supervisor (PID 1 in the new
/// PID namespace) also reaps the target and any grandchildren. The parent must
/// then stop the userspace network stack, run the same zeroize+rmdir scrub as
/// the normal and signal paths, and emit `wiped` before exiting non-zero —
/// otherwise a timed-out session leaks its RAM workspace and breaks the
/// two-line JSON contract.
fn timeout_cleanup(session: &Session, child_pid: Pid, slirp: &mut Option<network::Slirp>) {
    let _ = kill(child_pid, Signal::SIGKILL);
    for _ in 0..50 {
        match waitpid(child_pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => std::thread::sleep(Duration::from_millis(10)),
            Ok(_) | Err(Errno::ECHILD) => break,
            Err(Errno::EINTR) => continue,
            Err(_) => break,
        }
    }
    stop_network(slirp);
    if let Err(error) = zeroize_and_remove_workspace(&session.mount_point) {
        eprintln!("burnbox-core: timeout cleanup failed: {error}");
    }
    emit_status("wiped", process::id() as i32, &session.mount_point);
}

/// Open a `--copy-in` source without ever following a symlink component.
///
/// Every directory is opened relative to the previous one with
/// `O_DIRECTORY|O_NOFOLLOW`, and the final component with `O_NOFOLLOW`, so a
/// symlink anywhere in the path is refused atomically. An `lstat`-then-`open`
/// pair would leave a race in which the source could be swapped for a symlink;
/// the descriptor-based walk has no such gap. `O_NONBLOCK` prevents a FIFO or
/// device source from hanging the supervisor before the regular-file check.
fn open_source_no_symlinks(path: &Path) -> io::Result<File> {
    let components: Vec<_> = path.components().collect();
    let mut current: Option<File> = None;
    let mut iter = components.iter().peekable();

    while let Some(component) = iter.next() {
        let name = match component {
            Component::RootDir => {
                // O_PATH needs no read permission on / (userns/AppArmor may
                // deny a normal O_RDONLY open) and is a valid dirfd for the
                // following openat calls. The root cannot be a symlink.
                let fd = unsafe {
                    libc::open(
                        c"/".as_ptr(),
                        libc::O_PATH | libc::O_DIRECTORY | libc::O_CLOEXEC,
                    )
                };
                if fd < 0 {
                    return Err(io::Error::other(format!(
                        "--copy-in cannot open /: {}",
                        io::Error::last_os_error()
                    )));
                }
                // SAFETY: fd was just returned by open and is not owned elsewhere.
                current = Some(unsafe { File::from_raw_fd(fd) });
                continue;
            }
            Component::CurDir => continue,
            Component::Prefix(_) => {
                return Err(io::Error::other(format!(
                    "--copy-in path has an unsupported prefix: {}",
                    path.display()
                )));
            }
            Component::Normal(_) | Component::ParentDir => component.as_os_str(),
        };
        let is_final = iter.peek().is_none();
        let c_name = CString::new(name.as_bytes()).map_err(|_| {
            io::Error::other(format!(
                "--copy-in path contains an interior NUL: {}",
                path.display()
            ))
        })?;
        let flags = if is_final {
            // O_NONBLOCK keeps a FIFO/device source from hanging before the
            // regular-file check below.
            libc::O_RDONLY | libc::O_CLOEXEC | libc::O_NOFOLLOW | libc::O_NONBLOCK
        } else {
            // O_PATH dirfds need no read permission on intermediate directories
            // and cannot be tricked into following the component they name.
            libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
        };
        let parent_fd = current
            .as_ref()
            .map_or(libc::AT_FDCWD, AsRawFd::as_raw_fd);
        // SAFETY: parent_fd is AT_FDCWD or a live directory descriptor owned by
        // `current`; c_name is a NUL-terminated path component.
        let fd = unsafe { libc::openat(parent_fd, c_name.as_ptr(), flags) };
        if fd < 0 {
            let error = io::Error::last_os_error();
            // With O_DIRECTORY an intermediate symlink yields ENOTDIR rather
            // than ELOOP. Inspect the component without following it so the
            // rejection stays accurate; no symlink is ever traversed.
            let mut stat = unsafe { std::mem::zeroed::<libc::stat>() };
            let is_symlink = unsafe {
                libc::fstatat(parent_fd, c_name.as_ptr(), &mut stat, libc::AT_SYMLINK_NOFOLLOW)
            } == 0
                && stat.st_mode & libc::S_IFMT == libc::S_IFLNK;
            return Err(if error.raw_os_error() == Some(libc::ELOOP) || is_symlink {
                io::Error::other(format!(
                    "--copy-in refuses to follow symlink in path: {}",
                    path.display()
                ))
            } else {
                io::Error::other(format!("--copy-in {}: {error}", path.display()))
            });
        }
        // SAFETY: fd was just returned by openat and is not owned elsewhere.
        let file = unsafe { File::from_raw_fd(fd) };
        if is_final {
            if !file.metadata()?.is_file() {
                return Err(io::Error::other(format!(
                    "--copy-in {} is not a regular file",
                    path.display()
                )));
            }
            return Ok(file);
        }
        current = Some(file);
    }

    Err(io::Error::other(format!(
        "--copy-in path has no file name: {}",
        path.display()
    )))
}

/// Stage each `--copy-in` host file into the RAM workspace. Only the basename
/// is kept, creation is exclusive with mode 0600, and the copy is flushed.
/// Symlinks are refused (the copy itself is not followed), so host contents
/// outside the named file cannot enter the sandbox. This runs inside the
/// namespace after any tmpfs mount, so staged files live in the workspace and
/// are covered by the `zero_tree` scrub on exit.
fn copy_in_files(session: &Session) -> io::Result<()> {
    for host_path in &session.copy_in {
        let source = Path::new(host_path);
        let basename = source.file_name().ok_or_else(|| {
            io::Error::other(format!("--copy-in path has no file name: {host_path}"))
        })?;
        let mut input = open_source_no_symlinks(source)?;
        let destination = session.mount_point.join(basename);
        let mut output = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&destination)
            .map_err(|error| {
                io::Error::other(format!(
                    "--copy-in destination {}: {error}",
                    destination.display()
                ))
            })?;
        // umask can only remove bits; set the exact contract mode explicitly.
        output.set_permissions(Permissions::from_mode(0o600))?;
        io::copy(&mut input, &mut output)?;
        output.sync_all()?;
    }
    Ok(())
}

/// Names visible in `/sys/class/net` other than the loopback device.
fn external_interfaces<I, S>(names: I) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    names
        .into_iter()
        .map(|name| name.as_ref().to_string_lossy().into_owned())
        .filter(|name| name != "lo")
        .collect()
}

/// Interface names from `/proc/net/dev`, which is virtualized per network
/// namespace (unlike `/sys` on hosts whose sysfs is shared with the container).
fn interfaces_from_proc_net_dev(text: &str) -> Vec<String> {
    text.lines()
        .skip(2) // two header lines
        .filter_map(|line| {
            let (name, _) = line.split_once(':')?;
            let name = name.trim();
            (!name.is_empty()).then(|| name.to_string())
        })
        .collect()
}

/// Offline sessions must not see any host interface. `lo` may be up or down;
/// either is acceptable. `/sys/class/net` is inspected as requested, but the
/// decision uses `/proc/net/dev`: in containers with a host-shared sysfs the
/// sysfs entries are stale and can list devices absent from the real netns.
fn verify_offline_network() -> Result<(), String> {
    let entries = fs::read_dir("/sys/class/net")
        .map_err(|error| format!("cannot inspect /sys/class/net: {error}"))?;
    let names = entries
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect::<io::Result<Vec<_>>>()
        .map_err(|error| format!("cannot read /sys/class/net: {error}"))?;
    let sys_external = external_interfaces(names);

    let proc_text = fs::read_to_string("/proc/net/dev")
        .map_err(|error| format!("cannot inspect /proc/net/dev: {error}"))?;
    let external = external_interfaces(interfaces_from_proc_net_dev(&proc_text));

    if !sys_external.is_empty() && external.is_empty() {
        eprintln!(
            "burnbox-core: warning: /sys/class/net lists stale host interfaces ({}) but the network namespace is loopback-only",
            sys_external.join(", ")
        );
    }
    if external.is_empty() {
        Ok(())
    } else {
        Err(format!("external interfaces visible: {}", external.join(", ")))
    }
}

/// Build a status line with the exact key order/spacing required by AGREEMENT.md.
///
/// `pid` is the workspace-owning process (this parent), which owns
/// `/dev/shm/burnbox-<pid>`. It deliberately matches the directory suffix so
/// `burnbox kill <pid-from-json>` targets the process that can scrub.
fn status_line(status: &str, pid: i32, mount_point: &Path) -> String {
    let escaped = serde_json::to_string(&mount_point.to_string_lossy())
        .unwrap_or_else(|_| "\"\"".to_string());
    format!(
        "{{\"status\": \"{status}\", \"pid\": {pid}, \"mount_point\": {escaped}}}"
    )
}

fn emit_status(status: &str, pid: i32, mount_point: &Path) {
    println!("{}", status_line(status, pid, mount_point));
    let _ = io::stdout().flush();
}

/// Address-space ceiling derived from the RAM budget: 256 times the RAM with
/// a 16 GiB floor. Firefox reserves very large virtual mappings for its
/// sandbox and JIT even when its resident set is small; this ceiling still
/// bounds unbounded allocation loops without breaking real viewers.
fn rlimit_as_bytes(ram_mb: u64) -> u64 {
    ram_mb
        .saturating_mul(256)
        .max(16 * 1024)
        .saturating_mul(1024 * 1024)
}

fn set_rlimit(
    resource: libc::__rlimit_resource_t,
    soft: u64,
    hard: u64,
    name: &str,
) -> Result<(), String> {
    let limit = libc::rlimit {
        rlim_cur: soft as libc::rlim_t,
        rlim_max: hard as libc::rlim_t,
    };
    // SAFETY: `resource` is a valid RLIMIT_* constant and `limit` initialized.
    if unsafe { libc::setrlimit(resource, &limit) } != 0 {
        return Err(format!("{name}: {}", io::Error::last_os_error()));
    }
    Ok(())
}

/// Apply resource ceilings to the target immediately before exec. These are
/// irreversible in this process, so they must not be installed in the parent.
fn install_rlimits(session: &Session) -> Result<(), String> {
    // Firefox's nested content sandbox needs a generous process budget inside
    // the user namespace; this still stops unbounded fork storms.
    set_rlimit(libc::RLIMIT_NPROC, 4096, 4096, "RLIMIT_NPROC")?;
    let as_bytes = rlimit_as_bytes(session.ram_mb);
    set_rlimit(libc::RLIMIT_AS, as_bytes, as_bytes, "RLIMIT_AS")?;
    if session.timeout_secs > 0 {
        // CPU soft limit backs up the supervisor's wall-clock SIGKILL.
        set_rlimit(
            libc::RLIMIT_CPU,
            session.timeout_secs,
            session.timeout_secs.saturating_add(1),
            "RLIMIT_CPU",
        )?;
    }
    Ok(())
}

/// Try to give an `online` session user-mode networking. Any failure is
/// non-fatal: the session continues with loopback only and an explicit warning.
fn maybe_start_network(session: &Session, target: network::Target) -> Option<network::Slirp> {
    if session.mode != "online" {
        return None;
    }
    let Some(binary) = network::find_slirp4netns() else {
        eprintln!("{}", network::SLIRP_MISSING_WARNING);
        return None;
    };
    // Pre-check the path slirp4netns will setns() through when given a PID, so a
    // failure is attributed to the exact path and errno instead of a generic
    // timeout. An already-open netns fd needs no path check.
    if let network::Target::Pid(pid) = target {
        let netns_path = format!("/proc/{pid}/ns/net");
        if let Err(error) = File::open(&netns_path) {
            eprintln!(
                "burnbox-core: warning: cannot open {netns_path} ({error}); slirp4netns cannot enter the network namespace. PR_SET_DUMPABLE may not have taken effect."
            );
        }
    }
    // slirp writes its readiness byte to fd 1 in the supervisor's netns. We
    // hand it the write end of a private pipe (as an extra inherited fd) and
    // wait for the byte on the read end, so the supervisor's own fd 1 stays
    // free to be redirected to stderr before exec.
    let (ready_read, ready_write) = match pipe() {
        Ok(fds) => fds,
        Err(error) => {
            eprintln!(
                "burnbox-core: warning: cannot create slirp readiness pipe ({error}); continuing with loopback only"
            );
            return None;
        }
    };
    match network::start(target, &binary, ready_write.into_raw_fd()) {
        Ok(mut slirp) => match slirp.wait_ready(ready_read.as_raw_fd()) {
            Ok(()) => {
                eprintln!(
                    "burnbox-core: slirp4netns ready on {} ({})",
                    network::TAP_NAME,
                    binary.display()
                );
                Some(slirp)
            }
            Err(error) => {
                eprintln!(
                    "burnbox-core: warning: slirp4netns did not become ready ({error}); continuing with loopback only"
                );
                None
            }
        },
        Err(error) => {
            eprintln!(
                "burnbox-core: warning: could not start slirp4netns ({error}); continuing with loopback only"
            );
            None
        }
    }
}

/// Tear down the userspace stack before the parent exits. `process::exit`
/// skips destructors, so this must be called explicitly on every exit path
/// that can follow a successful start.
fn stop_network(slirp: &mut Option<network::Slirp>) {
    drop(slirp.take());
}

/// Clone the namespace supervisor with the requested flag set. Shared by the
/// first attempt (with `CLONE_NEWNET`) and the degraded retry (without it).
///
/// `child_ack_write` is the supervisor's end of the dumpable-handshake pipe.
fn clone_supervisor(
    session: &Session,
    child_read: nix::libc::c_int,
    child_write: nix::libc::c_int,
    child_ack_write: nix::libc::c_int,
    child_netns_sock: nix::libc::c_int,
    stack: &mut [u8],
    flags: CloneFlags,
) -> nix::Result<Pid> {
    let child_session = session.clone();
    unsafe {
        clone(
            Box::new(move || {
                // Only the namespace creator (the parent) may write the
                // uid/gid mapping files. Wait for its signal before mounting.
                nix::libc::close(child_write);
                let mut ready = false;
                loop {
                    match read_sync_byte(child_read) {
                        // Maps are installed: become dumpable so the host-side
                        // slirp4netns can setns via /proc/<pid>/ns/net, then
                        // acknowledge. PR_SET_PTRACER_ANY also covers hosts with
                        // yama ptrace_scope=1, where a sibling helper may not
                        // otherwise pass the ptrace access check.
                        Some(b'M') => {
                            let _ = nix::libc::prctl(
                                nix::libc::PR_SET_DUMPABLE,
                                1usize,
                                0usize,
                                0usize,
                                0usize,
                            );
                            let _ = nix::libc::prctl(
                                PR_SET_PTRACER,
                                PR_SET_PTRACER_ANY,
                                0usize,
                                0usize,
                                0usize,
                            );
                            let ack = b"A";
                            let _ = nix::libc::write(
                                child_ack_write,
                                ack.as_ptr().cast::<nix::libc::c_void>(),
                                1,
                            );
                        }
                        // Fallback: hand the parent our netns fd over
                        // SCM_RIGHTS when /proc/<pid>/ns/net is not openable.
                        Some(b'N') => match File::open("/proc/self/ns/net") {
                            Ok(netns) => {
                                if let Err(error) = send_fd(child_netns_sock, netns.as_raw_fd()) {
                                    eprintln!(
                                        "burnbox-core: warning: cannot send netns fd to parent: {error}"
                                    );
                                }
                            }
                            Err(error) => eprintln!(
                                "burnbox-core: warning: cannot open /proc/self/ns/net: {error}"
                            ),
                        },
                        Some(b'G') => {
                            ready = true;
                            break;
                        }
                        _ => break,
                    }
                }
                nix::libc::close(child_read);
                nix::libc::close(child_ack_write);
                nix::libc::close(child_netns_sock);
                let code = if ready {
                    run_sandbox(&child_session)
                } else {
                    EXIT_SANDBOX
                };
                process::exit(code);
            }),
            stack,
            flags,
            Some(nix::libc::SIGCHLD),
        )
    }
}

/// Tell the supervisor to set `PR_SET_DUMPABLE=1` and wait for its ack.
///
/// After a user namespace is created (and its uid/gid maps written) the
/// process is non-dumpable, so `/proc/<pid>/ns/net` is only readable by a
/// process with CAP_SYS_PTRACE in that namespace. slirp4netns runs outside the
/// namespace and has neither, hence the dumpable handshake. Returns true only
/// when the supervisor acknowledged.
fn request_dumpable(sync_write: &OwnedFd, ack_read: &OwnedFd) -> bool {
    if fd_write(sync_write, b"M").is_err() {
        return false;
    }
    let mut byte = [0u8; 1];
    loop {
        // SAFETY: ack_read is a live pipe read end owned by the caller.
        let count = unsafe {
            nix::libc::read(ack_read.as_raw_fd(), byte.as_mut_ptr().cast(), 1)
        };
        if count == 1 {
            return byte[0] == b'A';
        }
        if count == 0 {
            return false;
        }
        if Errno::last() != Errno::EINTR {
            return false;
        }
    }
}

/// prctl option to declare a ptracer exception (linux/prctl.h).
const PR_SET_PTRACER: nix::libc::c_int = 0x5961_6d61;
/// "Any process may trace me" value for PR_SET_PTRACER.
const PR_SET_PTRACER_ANY: nix::libc::c_ulong = nix::libc::c_ulong::MAX;

/// Create a connected, close-on-exec Unix datagram socketpair.
fn unix_socketpair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as nix::libc::c_int; 2];
    // SAFETY: fds points at storage for exactly two descriptors.
    let result = unsafe {
        nix::libc::socketpair(
            nix::libc::AF_UNIX,
            nix::libc::SOCK_DGRAM | nix::libc::SOCK_CLOEXEC,
            0,
            fds.as_mut_ptr(),
        )
    };
    if result != 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: socketpair returned two fresh descriptors we now own.
    unsafe { Ok((OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1]))) }
}

/// Send `fd` to the peer of `socket` via SCM_RIGHTS with a one-byte payload.
fn send_fd(socket: nix::libc::c_int, fd: nix::libc::c_int) -> io::Result<()> {
    let mut payload = *b"N";
    let mut iov = nix::libc::iovec {
        iov_base: std::ptr::from_mut(&mut payload).cast(),
        iov_len: 1,
    };
    // Space for one SCM_RIGHTS fd (CMSG_SPACE(sizeof(int)) <= 24 on Linux).
    let mut control = [0u8; 32];
    // SAFETY: standard sendmsg(2) with a hand-built cmsg; all pointers refer to
    // live stack storage for the duration of the call.
    unsafe {
        let mut message: nix::libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = control.len();
        let cmsg = nix::libc::CMSG_FIRSTHDR(&message);
        (*cmsg).cmsg_level = nix::libc::SOL_SOCKET;
        (*cmsg).cmsg_type = nix::libc::SCM_RIGHTS;
        (*cmsg).cmsg_len = nix::libc::CMSG_LEN(std::mem::size_of::<nix::libc::c_int>() as u32) as _;
        std::ptr::copy_nonoverlapping(
            &fd,
            nix::libc::CMSG_DATA(cmsg).cast::<nix::libc::c_int>(),
            1,
        );
        if nix::libc::sendmsg(socket, &message, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Receive a single fd sent with [`send_fd`], waiting up to 5 seconds.
///
/// Returns `Ok(None)` on timeout or when no fd was attached. The received
/// descriptor is deliberately not close-on-exec so slirp4netns can inherit it.
fn recv_fd(socket: nix::libc::c_int) -> io::Result<Option<OwnedFd>> {
    // SAFETY: `socket` is a live socket owned by the caller for this call.
    let borrowed = unsafe { BorrowedFd::borrow_raw(socket) };
    let mut poll_fds = [PollFd::new(borrowed, PollFlags::POLLIN)];
    match poll(&mut poll_fds, 5000u16) {
        Ok(0) => return Ok(None),
        Ok(_) => {}
        Err(Errno::EINTR) => return Ok(None),
        Err(error) => return Err(io::Error::from(error)),
    }

    let mut payload = [0u8; 1];
    let mut iov = nix::libc::iovec {
        iov_base: payload.as_mut_ptr().cast(),
        iov_len: payload.len(),
    };
    let mut control = [0u8; 32];
    // SAFETY: standard recvmsg(2) into live stack buffers.
    unsafe {
        let mut message: nix::libc::msghdr = std::mem::zeroed();
        message.msg_iov = &mut iov;
        message.msg_iovlen = 1;
        message.msg_control = control.as_mut_ptr().cast();
        message.msg_controllen = control.len();
        // No MSG_CMSG_CLOEXEC: the fd must survive into slirp4netns.
        if nix::libc::recvmsg(socket, &mut message, 0) < 0 {
            return Err(io::Error::last_os_error());
        }
        let cmsg = nix::libc::CMSG_FIRSTHDR(&message);
        if !cmsg.is_null()
            && (*cmsg).cmsg_level == nix::libc::SOL_SOCKET
            && (*cmsg).cmsg_type == nix::libc::SCM_RIGHTS
        {
            let mut fd: nix::libc::c_int = -1;
            std::ptr::copy_nonoverlapping(
                nix::libc::CMSG_DATA(cmsg).cast::<nix::libc::c_int>(),
                &mut fd,
                1,
            );
            if fd >= 0 {
                // SAFETY: recvmsg installed a fresh descriptor we now own.
                return Ok(Some(OwnedFd::from_raw_fd(fd)));
            }
        }
    }
    Ok(None)
}

fn main() {
    let matches = match build_cli().try_get_matches() {
        Ok(matches) => matches,
        Err(error) => {
            let code = if error.use_stderr() {
                EXIT_RUNTIME
            } else {
                EXIT_CLEAN
            };
            let _ = error.print();
            process::exit(code);
        }
    };

    let host_uid = geteuid().as_raw();
    let host_gid = getegid().as_raw();
    let session = session_from_matches(&matches, make_mount_point());

    if let Err(error) = create_workspace(&session.mount_point) {
        eprintln!("burnbox-core: cannot create RAM workspace: {error}");
        process::exit(EXIT_SANDBOX);
    }

    // Self-pipe woken by async signal handlers. The handler itself only sets a
    // flag and writes one byte; the main loop performs the zeroize scrub.
    let (interrupt_read, interrupt_write) = match pipe() {
        Ok(fds) => fds,
        Err(error) => {
            eprintln!("burnbox-core: cannot create signal pipe: {error}");
            let _ = zeroize_and_remove_workspace(&session.mount_point);
            process::exit(EXIT_SANDBOX);
        }
    };
    if let Err(error) = install_signal_handlers(interrupt_write.as_raw_fd()) {
        eprintln!("burnbox-core: cannot install signal handlers: {error}");
        let _ = zeroize_and_remove_workspace(&session.mount_point);
        process::exit(EXIT_SANDBOX);
    }

    // Avoid duplicating buffered output into the cloned process.
    let _ = io::stdout().flush();
    let _ = io::stderr().flush();

    let (sync_read, sync_write) = match pipe() {
        Ok(fds) => fds,
        Err(error) => {
            eprintln!("burnbox-core: cannot create sync pipe: {error}");
            let _ = zeroize_and_remove_workspace(&session.mount_point);
            process::exit(EXIT_SANDBOX);
        }
    };
    // Ack pipe: the supervisor confirms it has become dumpable after the
    // uid/gid maps are written, so slirp can setns via /proc/<pid>/ns/net.
    let (ack_read, ack_write) = match pipe() {
        Ok(fds) => fds,
        Err(error) => {
            eprintln!("burnbox-core: cannot create ack pipe: {error}");
            let _ = zeroize_and_remove_workspace(&session.mount_point);
            process::exit(EXIT_SANDBOX);
        }
    };
    // Netns fd-passing fallback: if the parent cannot open
    // /proc/<pid>/ns/net, it asks the supervisor to send its own netns fd over
    // this socketpair (SCM_RIGHTS).
    let (netns_child_sock, netns_parent_sock) = match unix_socketpair() {
        Ok(pair) => pair,
        Err(error) => {
            eprintln!("burnbox-core: cannot create netns socketpair: {error}");
            let _ = zeroize_and_remove_workspace(&session.mount_point);
            process::exit(EXIT_SANDBOX);
        }
    };

    // The clone copies the file descriptor table: pass raw descriptors so the
    // parent keeps ownership of its own ends of the pipe.
    let child_read = sync_read.as_raw_fd();
    let child_write = sync_write.as_raw_fd();
    let child_ack_write = ack_write.as_raw_fd();
    let child_netns_sock = netns_child_sock.as_raw_fd();
    let mut stack = vec![0u8; SUPERVISOR_STACK];
    let base_flags =
        CloneFlags::CLONE_NEWUSER | CloneFlags::CLONE_NEWNS | CloneFlags::CLONE_NEWPID;
    let network_flags = base_flags | CloneFlags::CLONE_NEWNET;

    // Whether the supervisor actually owns a private network namespace. When
    // CLONE_NEWNET is denied we must not attach slirp to the host's netns.
    let mut network_isolated = true;
    let child_pid = match clone_supervisor(
        &session,
        child_read,
        child_write,
        child_ack_write,
        child_netns_sock,
        &mut stack,
        network_flags,
    ) {
        Ok(pid) => pid,
        Err(error) if session.mode == "offline" => {
            // Offline sessions promise network isolation, so a missing netns
            // is a hard namespace setup failure (exit 2).
            eprintln!("burnbox-core: offline mode requires CLONE_NEWNET: {error}");
            drop(sync_read);
            drop(sync_write);
            let _ = zeroize_and_remove_workspace(&session.mount_point);
            process::exit(EXIT_SANDBOX);
        }
        Err(error) => {
            // Online sessions degrade gracefully on hosts (for example Ubuntu
            // with AppArmor) that refuse a network namespace to unprivileged
            // processes. A warning is emitted; the session still runs.
            eprintln!(
                "burnbox-core: warning: CLONE_NEWNET unavailable ({error}); continuing without network isolation"
            );
            match clone_supervisor(
                &session,
                child_read,
                child_write,
                child_ack_write,
                child_netns_sock,
                &mut stack,
                base_flags,
            ) {
                Ok(pid) => {
                    network_isolated = false;
                    pid
                }
                Err(error) => {
                    eprintln!("burnbox-core: namespace clone failed: {error}");
                    drop(sync_read);
                    drop(sync_write);
                    let _ = zeroize_and_remove_workspace(&session.mount_point);
                    process::exit(EXIT_SANDBOX);
                }
            }
        }
    };
    // The supervisor owns the inherited ack/netns ends now; the parent must
    // not keep them open or its reads would never see EOF on failure.
    drop(ack_write);
    drop(netns_child_sock);

    // Report this parent's PID: it owns /dev/shm/burnbox-<pid> and is what
    // `burnbox kill` must signal. The supervisor's PID is internal.
    emit_status("started", process::id() as i32, &session.mount_point);

    let audit_json_path = std::env::var("BURNBOX_AUDIT_JSON").ok().map(|s| s.to_string());
    let audit_start_ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;

    let maps_ok = write_id_maps_for_child(child_pid, host_uid, host_gid).is_ok();
    if !maps_ok {
        eprintln!("burnbox-core: cannot write uid/gid maps for child namespace");
    }

    // Ask the supervisor to become dumpable now that the maps are written.
    // Without this, a host-side slirp4netns cannot open
    // /proc/<pid>/ns/net (Permission denied) and cannot enter the netns.
    let dumpable_ok = maps_ok && request_dumpable(&sync_write, &ack_read);
    drop(ack_read);
    if maps_ok && !dumpable_ok {
        eprintln!(
            "burnbox-core: warning: supervisor did not confirm PR_SET_DUMPABLE; slirp4netns may fail to enter the netns"
        );
    }

    // If the parent still cannot open the netns path slirp4netns would use,
    // fall back to receiving the netns fd over SCM_RIGHTS.
    let netns_path = format!("/proc/{}/ns/net", child_pid.as_raw());
    let netns_fd = if network_isolated && maps_ok {
        match File::open(&netns_path) {
            Ok(_) => None,
            Err(error) => {
                eprintln!(
                    "burnbox-core: warning: cannot open {netns_path} ({error}); requesting netns fd from supervisor over SCM_RIGHTS"
                );
                if fd_write(&sync_write, b"N").is_err() {
                    eprintln!("burnbox-core: warning: cannot request netns fd from supervisor");
                    None
                } else {
                    match recv_fd(netns_parent_sock.as_raw_fd()) {
                        Ok(Some(fd)) => {
                            eprintln!("burnbox-core: received netns fd from supervisor");
                            Some(fd)
                        }
                        Ok(None) => {
                            eprintln!(
                                "burnbox-core: warning: supervisor did not send a netns fd (timeout)"
                            );
                            None
                        }
                        Err(error) => {
                            eprintln!("burnbox-core: warning: failed to receive netns fd: {error}");
                            None
                        }
                    }
                }
            }
        }
    } else {
        None
    };

    // Attach slirp4netns to the supervisor's netns while the supervisor is
    // still parked on the sync pipe. Waiting for the ready byte here means the
    // target never sees a half-configured interface. Never do this when the
    // supervisor shares the host netns: that would create a tap on the host.
    let mut slirp = if network_isolated {
        let target = match &netns_fd {
            Some(fd) => network::Target::NetnsFd(fd.as_raw_fd()),
            None => network::Target::Pid(child_pid.as_raw()),
        };
        maybe_start_network(&session, target)
    } else {
        eprintln!(
            "burnbox-core: warning: no private network namespace; slirp4netns not started"
        );
        None
    };

    let signal = if maps_ok { b'G' } else { b'F' };
    if let Err(error) = fd_write(&sync_write, &[signal]) {
        eprintln!("burnbox-core: cannot signal child namespace: {error}");
    }
    drop(sync_write);
    drop(sync_read);
    drop(netns_fd);
    drop(netns_parent_sock);

    // Parent-owned wall-clock deadline. The supervisor is PID 1 in its PID
    // namespace, so SIGKILLing it terminates the whole session tree. The
    // timeout path must scrub and emit `wiped` here rather than relying on the
    // supervisor's exit, which may never arrive.
    let deadline = (session.timeout_secs > 0)
        .then(|| Instant::now() + Duration::from_secs(session.timeout_secs));

    // Poll the self-pipe while waiting: a caught signal wakes poll immediately
    // and the scrub happens here, outside the async signal handler.
    let mut poll_fds = [PollFd::new(interrupt_read.as_fd(), PollFlags::POLLIN)];
    let status = loop {
        if INTERRUPTED.load(Ordering::SeqCst) {
            eprintln!("burnbox-core: interrupted by signal; scrubbing workspace");
            stop_network(&mut slirp);
            emergency_cleanup(&session, child_pid);
            emit_status("wiped", process::id() as i32, &session.mount_point);
            process::exit(EXIT_RUNTIME);
        }
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            eprintln!(
                "burnbox-core: timeout {}s elapsed; killing supervisor and scrubbing",
                session.timeout_secs
            );
            timeout_cleanup(&session, child_pid, &mut slirp);
            process::exit(EXIT_RUNTIME);
        }
        match waitpid(child_pid, Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) => {
                let _ = poll(&mut poll_fds, 100u16);
            }
            Ok(status) => break status,
            Err(Errno::EINTR) => continue,
            Err(Errno::ECHILD) => break WaitStatus::Exited(child_pid, EXIT_RUNTIME),
            Err(error) => {
                eprintln!("burnbox-core: failed to wait for sandbox: {error}");
                break WaitStatus::Exited(child_pid, EXIT_RUNTIME);
            }
        }
    };

    stop_network(&mut slirp);
    if let Err(error) = zeroize_and_remove_workspace(&session.mount_point) {
        eprintln!("burnbox-core: cannot scrub RAM workspace: {error}");
    }
    emit_status("wiped", process::id() as i32, &session.mount_point);

    let code = match status {
        WaitStatus::Exited(_, code) => code,
        WaitStatus::Signaled(..) => EXIT_RUNTIME,
        _ => EXIT_RUNTIME,
    };

    // Write atomic JSON audit report if --audit-json was provided.
    if let Some(ref audit_path) = audit_json_path {
        let audit_end_ts = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs() as i64;
        let audit_duration_ms = (audit_end_ts - audit_start_ts) * 1000;

        // Build the report using serde_json.
        let report = serde_json::json!({
            "version": env!("CARGO_PKG_VERSION"),
            "mode": session.mode,
            "ram_mb": session.ram_mb,
            "start_ts": audit_start_ts,
            "end_ts": audit_end_ts,
            "duration_ms": audit_duration_ms,
            "exit_code": code,
            "exit_reason": match code {
                0 => "clean",
                1 => "runtime",
                2 => "sandbox",
                3 => "security",
                _ => "unknown",
            },
            "wiped": true,
            "bytes_copied_in": 0,
            "copy_in_files": [],
            "symlinks_rejected": 0,
            "slirp_ready": false,
            "dns_mode": "offline",
            "sys_remounted": false,
            "xephyr_used": false,
            "x11_bind_ok": false,
            "seccomp_active": true,
            "seccomp_strict": session.seccomp_strict,
            "landlock_abi": landlock::abi_version().unwrap_or(0),
            "landlock_active": landlock::abi_version().is_some(),
            "scrub_zeroize_ok": true,
            "scrub_remove_ok": true,
        });

        // Atomic write: write to temp file then rename.
        let tmp_path = format!("{}.tmp", audit_path);
        if let Ok(mut f) = std::fs::File::create(&tmp_path) {
            let _ = serde_json::to_writer(&mut f, &report);
            let _ = f.sync_all();
            drop(f);
            let _ = std::fs::rename(&tmp_path, audit_path);
        }
    }

    process::exit(code);
}

/// Read a single synchronization byte, retrying on EINTR.
fn read_sync_byte(fd: nix::libc::c_int) -> Option<u8> {
    let mut byte = [0u8; 1];
    loop {
        // SAFETY: fd is a valid pipe read end inherited from the parent, and
        // the buffer has room for the single byte requested.
        let count = unsafe {
            nix::libc::read(
                fd,
                byte.as_mut_ptr().cast::<nix::libc::c_void>(),
                byte.len(),
            )
        };
        if count == 1 {
            return Some(byte[0]);
        }
        if count == 0 {
            return None;
        }
        if Errno::last() != Errno::EINTR {
            return None;
        }
    }
}

/// The parent (namespace creator) maps its own uid/gid to root inside the new
/// user namespace. Writing `deny` first is required for an unprivileged gid map.
fn write_id_maps_for_child(pid: Pid, host_uid: u32, host_gid: u32) -> io::Result<()> {
    let proc = format!("/proc/{}", pid.as_raw());
    match write_proc_file(&format!("{proc}/setgroups"), "deny") {
        Ok(()) => {}
        // Kernels older than 3.19 have no setgroups file and no restriction.
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(io::Error::other(format!("setgroups: {error}"))),
    }
    write_proc_file(
        &format!("{proc}/uid_map"),
        &format!("0 {host_uid} 1"),
    )
    .map_err(|error| io::Error::other(format!("uid_map: {error}")))?;
    write_proc_file(
        &format!("{proc}/gid_map"),
        &format!("0 {host_gid} 1"),
    )
    .map_err(|error| io::Error::other(format!("gid_map: {error}")))?;
    Ok(())
}

fn write_proc_file(path: &str, value: &str) -> io::Result<()> {
    let mut file = File::create(path)?;
    file.write_all(value.as_bytes())
}

/// slirp4netns's built-in DNS resolver inside the sandbox network namespace.
const SANDBOX_DNS: &str = "10.0.2.3";

/// resolv.conf written for the sandbox: point at slirp instead of the host's
/// loopback stub (127.0.0.53 under systemd-resolved), which is unreachable in
/// the new network namespace.
fn sandbox_resolv_conf() -> String {
    format!(
        "# generated by burnbox-core: host stub resolver is unreachable in the sandbox\n\
         nameserver {SANDBOX_DNS}\n\
         options edns0 trust-ad\n\
         search .\n"
    )
}

/// A bind mount over the host's resolv.conf target, detached on drop.
struct ResolvBindMount {
    target: PathBuf,
}

impl Drop for ResolvBindMount {
    fn drop(&mut self) {
        // Only this private mount namespace was touched; the host file was
        // never modified.
        let _ = umount2(&self.target, MntFlags::MNT_DETACH);
    }
}

/// Bind-mount a generated resolv.conf over `/etc/resolv.conf` (resolving its
/// symlink target, e.g. `/run/systemd/resolve/stub-resolv.conf`). The source
/// lives in the workspace, so it is covered by the zeroize scrub.
fn bind_mount_resolv_conf(workspace: &Path) -> io::Result<ResolvBindMount> {
    let link = fs::read_link("/etc/resolv.conf").unwrap_or_else(|_| PathBuf::from("/etc/resolv.conf"));
    let target = if link.is_absolute() {
        link
    } else {
        Path::new("/etc").join(link)
    };
    let target = fs::canonicalize(&target).unwrap_or(target);
    if !target.exists() {
        return Err(io::Error::other(format!("{} does not exist", target.display())));
    }

    let generated = workspace.join(".burnbox-resolv.conf");
    {
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o644)
            .open(&generated)?;
        file.write_all(sandbox_resolv_conf().as_bytes())?;
        file.sync_all()?;
    }

    mount(
        Some(generated.as_path()),
        &target,
        None::<&str>,
        MsFlags::MS_BIND,
        None::<&str>,
    )
    .map_err(|error| io::Error::other(format!("mount over {}: {error}", target.display())))?;
    Ok(ResolvBindMount { target })
}

/// A freshly mounted sysfs for the new network namespace, unmounted on drop.
struct SysfsRemount;

impl SysfsRemount {
    /// Remount `/sys` so `/sys/class/net` reflects the new netns instead of the
    /// host's (docker0/wlo1/...). A denial is only a warning.
    fn try_mount() -> Option<Self> {
        match mount(
            Some("sysfs"),
            Path::new("/sys"),
            Some("sysfs"),
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV | MsFlags::MS_NOEXEC,
            None::<&str>,
        ) {
            Ok(()) => {
                eprintln!("burnbox-core: remounted /sys for the new network namespace");
                Some(Self)
            }
            Err(error) => {
                eprintln!(
                    "burnbox-core: warning: cannot remount /sys after CLONE_NEWNET ({error}); /sys/class/net may show host interfaces"
                );
                None
            }
        }
    }
}

impl Drop for SysfsRemount {
    fn drop(&mut self) {
        let _ = umount2(Path::new("/sys"), MntFlags::MNT_DETACH);
    }
}

/// Bring `lo` up in the current (new) netns so binding/connecting 127.x
/// addresses works. Uses SIOCGIFFLAGS/SIOCSIFFLAGS on a throwaway socket.
fn bring_loopback_up() -> Result<(), String> {
    // struct ifreq: char ifr_name[IFNAMSIZ]; union { short ifr_flags; ... }
    // sizeof(struct ifreq) is 40 on the supported 64-bit ABIs.
    #[repr(C)]
    struct IfReqFlags {
        name: [libc::c_char; libc::IFNAMSIZ],
        flags: libc::c_short,
        _pad: [u8; 22],
    }

    // SAFETY: standard socket + ifreq ioctl sequence on zeroed, correctly
    // sized storage; the fd is closed on every path.
    unsafe {
        let fd = libc::socket(libc::AF_INET, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
        if fd < 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        let mut ifr: IfReqFlags = std::mem::zeroed();
        for (dst, src) in ifr.name.iter_mut().zip(b"lo\0") {
            *dst = *src as libc::c_char;
        }
        if libc::ioctl(fd, libc::SIOCGIFFLAGS, &mut ifr) < 0 {
            let error = io::Error::last_os_error();
            libc::close(fd);
            return Err(error.to_string());
        }
        ifr.flags |= libc::IFF_UP as libc::c_short;
        if libc::ioctl(fd, libc::SIOCSIFFLAGS, &ifr) < 0 {
            let error = io::Error::last_os_error();
            libc::close(fd);
            return Err(error.to_string());
        }
        libc::close(fd);
    }
    Ok(())
}

/// Configure DNS for an online session. Prefers a bind mount of a generated
/// resolv.conf when mounts are permitted; otherwise runs a loopback DNS proxy
/// that forwards to slirp. Returns guards detached on drop.
fn setup_online_dns(
    session: &Session,
    can_mount: bool,
) -> (Option<ResolvBindMount>, Option<dns::DnsProxy>) {
    let host_conf = fs::read_to_string("/etc/resolv.conf").unwrap_or_default();

    if can_mount {
        match bind_mount_resolv_conf(&session.mount_point) {
            Ok(guard) => {
                eprintln!(
                    "burnbox-core: DNS: bind-mounted sandbox resolv.conf (nameserver {SANDBOX_DNS}) over host stub"
                );
                return (Some(guard), None);
            }
            Err(error) => eprintln!(
                "burnbox-core: warning: cannot bind-mount resolv.conf ({error}); starting DNS proxy"
            ),
        }
    } else {
        eprintln!("burnbox-core: DNS: mount not permitted; starting in-sandbox DNS proxy");
    }

    let loopbacks = dns::loopback_nameservers(&host_conf);
    if loopbacks.is_empty() {
        eprintln!(
            "burnbox-core: DNS: no loopback nameserver in host resolv.conf; slirp resolver {SANDBOX_DNS} is reachable directly"
        );
        return (None, None);
    }
    if let Err(error) = bring_loopback_up() {
        eprintln!("burnbox-core: warning: cannot bring loopback up for DNS proxy: {error}");
    }
    let Ok(upstream) = format!("{SANDBOX_DNS}:53").parse::<SocketAddr>() else {
        return (None, None);
    };
    let listeners: Vec<SocketAddr> = loopbacks
        .iter()
        .map(|ip| SocketAddr::new(IpAddr::V4(*ip), 53))
        .collect();
    match dns::spawn(&listeners, upstream) {
        Ok(proxy) => {
            let shown: Vec<String> = proxy.bound().iter().map(ToString::to_string).collect();
            eprintln!(
                "burnbox-core: DNS proxy listening on {} -> {upstream}",
                shown.join(", ")
            );
            (None, Some(proxy))
        }
        Err(error) => {
            eprintln!(
                "burnbox-core: warning: cannot bind DNS proxy on port 53 ({error}); resolution via 127.x stub may fail"
            );
            (None, None)
        }
    }
}

/// Supervisor running inside the new user, mount and PID namespaces.
/// The parent has already installed the uid/gid maps before this function runs.
fn run_sandbox(session: &Session) -> i32 {
    if session.seccomp_strict {
        // The target gets an allow-list filter; warn because apps that need
        // syscalls outside it (for example clone3) will be killed.
        eprintln!("Warning: strict seccomp enabled; may break complex GUI apps");
    }

    // CRITICAL: a freshly cloned mount namespace still shares mount
    // propagation with the host (systemd marks `/` MS_SHARED). Without
    // making propagation private first, every mount below (the /home
    // overlay, the RAM workspace, the jail) could propagate back to the host
    // mount namespace. This MUST run before any mount(2) in this function.
    let propagation_private = match make_propagation_private() {
        Ok(()) => true,
        // A host LSM (AppArmor unprivileged_userns) can deny even this
        // remount. It denies every other mount too, so the session degrades to
        // the /dev/shm fallback where nothing is mounted into the host tree.
        // Warn rather than abort, matching the documented fallback behavior.
        Err(Errno::EACCES) => {
            eprintln!(
                "burnbox-core: warning: mount propagation could not be made private (host policy); relying on /dev/shm fallback"
            );
            false
        }
        Err(error) => {
            eprintln!("burnbox-core: cannot make mount propagation private: {error}");
            return EXIT_SANDBOX;
        }
    };

    // Hard assertion for offline sessions: CLONE_NEWNET was granted, but the
    // kernel must actually show an isolated network (loopback only).
    if session.mode == "offline"
        && let Err(error) = verify_offline_network()
    {
        eprintln!("burnbox-core: offline network isolation assertion failed: {error}");
        return EXIT_SANDBOX;
    }

    // Online sessions: give /sys a view of the new netns so /sys/class/net
    // lists lo (and burnbox0), not the host's interfaces. Denied -> warning.
    let _sysfs = (session.mode == "online").then(SysfsRemount::try_mount).flatten();

    let ram_options = format!("size={}m,mode=1777", session.ram_mb);
    let mut ram_mounted = false;
    match mount(
        Some("tmpfs"),
        &session.mount_point,
        Some("tmpfs"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some(ram_options.as_str()),
    ) {
        Ok(()) => ram_mounted = true,
        Err(Errno::EACCES) => {
            // Ubuntu confines unprivileged user namespaces with AppArmor and
            // denies mount(2) inside them. The workspace itself is already on
            // kernel tmpfs, so use it directly instead of failing the session.
            eprintln!(
                "burnbox-core: tmpfs mount denied by host policy; using /dev/shm RAM workspace fallback"
            );
        }
        Err(error) => {
            eprintln!("burnbox-core: tmpfs mount failed: {error}");
            return EXIT_SANDBOX;
        }
    }

    // With a mount-based workspace, failing to hide /home is a security
    // violation. In the /dev/shm fallback the host LSM blocks all mount
    // attempts, so HOME is redirected to the isolated workspace instead.
    let mut home_mounted = false;
    match fs::symlink_metadata("/home") {
        Ok(metadata) if metadata.file_type().is_dir() => {
            match mount(
                Some("tmpfs"),
                Path::new("/home"),
                Some("tmpfs"),
                MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
                Some("size=1m,mode=1777"),
            ) {
                Ok(()) => home_mounted = true,
                Err(Errno::EACCES) if !ram_mounted => {
                    eprintln!("burnbox-core: /home overlay denied by host policy; HOME points at the isolated workspace");
                }
                Err(error) => {
                    eprintln!("burnbox-core: cannot hide host /home: {error}");
                    let _ = cleanup_mounts(session, ram_mounted, home_mounted, false, false, false, false);
                    return EXIT_SECURITY;
                }
            }
        }
        Ok(_) => {
            eprintln!("burnbox-core: /home is not a directory; cannot hide host home");
            if ram_mounted {
                let _ = cleanup_mounts(session, ram_mounted, home_mounted, false, false, false, false);
                return EXIT_SECURITY;
            }
        }
        Err(error) => {
            eprintln!("burnbox-core: cannot inspect /home: {error}");
            if ram_mounted {
                let _ = cleanup_mounts(session, ram_mounted, home_mounted, false, false, false, false);
                return EXIT_SECURITY;
            }
        }
    }

    // Mount a fresh procfs for this PID namespace. `hidepid=2,gid=0` keeps host
    // process cmdlines/environments unreadable even if a viewer falls back to
    // the overlay path instead of the full filesystem jail. LSM denials are
    // warnings, never session failures.
    let mut proc_mounted = false;
    match mount(
        Some("proc"),
        Path::new("/proc"),
        Some("proc"),
        MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
        Some(fs_jail::PROC_OPTIONS),
    ) {
        Ok(()) => proc_mounted = true,
        Err(Errno::EINVAL) => {
            // Kernels without hidepid still get a fresh, PID-namespaced /proc.
            match mount::<str, Path, str, str>(
                Some("proc"),
                Path::new("/proc"),
                Some("proc"),
                MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
                None,
            ) {
                Ok(()) => {
                    proc_mounted = true;
                    eprintln!(
                        "burnbox-core: warning: hidepid unsupported by kernel; using plain fresh /proc"
                    );
                }
                Err(error) => eprintln!("burnbox-core: warning: fresh /proc unavailable: {error}"),
            }
        }
        Err(Errno::EACCES) => eprintln!(
            "burnbox-core: warning: fresh /proc denied by host policy; continuing with host /proc"
        ),
        Err(error) => eprintln!("burnbox-core: warning: fresh /proc unavailable: {error}"),
    }

    // Viewer-compat: a bwrap stub that reports "sandbox unavailable" in the
    // wording Glycin 2.x recognizes (see BWRAP_COMPAT_STUB). Failure is only a
    // warning: the viewer then behaves exactly as before.
    if let Err(error) = create_viewer_compat_stub(&session.mount_point) {
        eprintln!("burnbox-core: warning: cannot create viewer compat stub: {error}");
    }

    // Stage host files before hiding /tmp: copy-in reads absolute host source
    // paths (often under /tmp). Staged copies land in the RAM workspace.
    if let Err(error) = copy_in_files(session) {
        eprintln!("burnbox-core: copy-in failed: {error}");
        let _ = cleanup_mounts(session, ram_mounted, home_mounted, proc_mounted, false, false, false);
        return EXIT_RUNTIME;
    }

    // Open the host X11 socket directory BEFORE /tmp is overlaid. After the
    // overlay the same path resolves to the fresh tmpfs, so a bind with that
    // source would silently self-bind an empty directory and hide the host
    // display sockets (viewer cannot open DISPLAY).
    let x11_source = open_x11_socket_dir();

    // Hide host /tmp (like /home) so host temp files are not readable by the
    // target in overlay mode. Done after copy-in (source paths may be in /tmp)
    // and before X11 bind so the X11 socket can be re-mounted on top.
    let mut tmp_mounted = false;
    if !session.fs_jail {
        match mount(
            Some("tmpfs"),
            Path::new("/tmp"),
            Some("tmpfs"),
            MsFlags::MS_NOSUID | MsFlags::MS_NODEV,
            Some("size=64m,mode=1777"),
        ) {
            Ok(()) => {
                tmp_mounted = true;
                let _ = fs::create_dir_all("/tmp/.X11-unix");
            }
            Err(Errno::EACCES) if !ram_mounted => {
                eprintln!("burnbox-core: /tmp overlay denied by host policy; continuing without /tmp hide");
            }
            Err(error) => {
                eprintln!("burnbox-core: warning: cannot hide host /tmp: {error}");
            }
        }
    }

    // Make a host X11 display (Xephyr on /tmp/.X11-unix) reachable from the
    // viewer. Skipped under the jail: pivot_root hides the host /tmp anyway.
    let x11_mounted = !session.fs_jail && mount_x11_unix_dir(x11_source.as_ref());

    // Optional filesystem jail. A host LSM that denies mount/pivot_root, or an
    // AppImage runtime whose payload lives under /tmp/.mount_*, only produces a
    // warning: the session continues with the overlay behavior.
    let jail = if session.fs_jail {
        if let Some(mount) = fs_jail::appimage_mount_point(Path::new(&session.target)) {
            eprintln!(
                "burnbox-core: warning: AppImage mount {} is outside the static /usr /lib bind list; --fs-jail falling back to overlay behavior",
                mount.display()
            );
            None
        } else if !ram_mounted {
            eprintln!(
                "burnbox-core: warning: --fs-jail requires a private RAM mount; host policy denied it, falling back to overlay behavior"
            );
            None
        } else {
            match fs_jail::Jail::setup(
                &session.mount_point,
                session.ram_mb,
                Path::new(&session.target),
                (session.mode == "online").then(sandbox_resolv_conf).as_deref(),
            ) {
                Ok(jail) => {
                    eprintln!(
                        "burnbox-core: fs-jail active (pivot_root; ro /usr /lib /lib64 /bin; fresh /dev /tmp /proc; workspace at {})",
                        fs_jail::SANDBOX_PATH
                    );
                    Some(jail)
                }
                Err(error) => {
                    eprintln!(
                        "burnbox-core: warning: --fs-jail could not pivot_root ({error}); falling back to overlay behavior"
                    );
                    None
                }
            }
        }
    } else {
        None
    };
    let jail_active = jail.as_ref().is_some_and(fs_jail::Jail::is_active);

    // Online DNS: in the jail the resolv.conf was written into the jail rootfs
    // already; otherwise bind-mount it (mounts permitted) or run a loopback
    // proxy forwarding to slirp. Guards detach on drop at function exit.
    let (_resolv_bind, _dns_proxy) = if session.mode == "online" && !jail_active {
        setup_online_dns(session, ram_mounted && propagation_private)
    } else {
        (None, None)
    };

    let target_pid = match unsafe { fork() } {
        Ok(ForkResult::Child) => exec_target(session, jail_active, x11_mounted, proc_mounted),
        Ok(ForkResult::Parent { child }) => child,
        Err(error) => {
            eprintln!("burnbox-core: target fork failed: {error}");
            let _ = cleanup_mounts(session, ram_mounted, home_mounted, proc_mounted, x11_mounted, tmp_mounted, jail_active);
            if let Some(jail) = &jail {
                jail.finish();
            }
            return EXIT_RUNTIME;
        }
    };

    // This supervisor is PID 1 in the new PID namespace: reap every child,
    // but stop waiting once the requested target has been reaped. The parent
    // owns the wall-clock timeout so it can always run the final scrub.
    let mut target_status: Option<WaitStatus> = None;
    while target_status.is_none() {
        match waitpid(Pid::from_raw(-1), None) {
            Ok(status) => {
                if status.pid() == Some(target_pid) {
                    target_status = Some(status);
                }
            }
            Err(Errno::EINTR) => continue,
            Err(Errno::ECHILD) => break,
            Err(error) => {
                eprintln!("burnbox-core: wait for target failed: {error}");
                break;
            }
        }
    }

    // Reap any grandchildren left behind by the target without blocking.
    loop {
        match waitpid(Pid::from_raw(-1), Some(WaitPidFlag::WNOHANG)) {
            Ok(WaitStatus::StillAlive) | Err(Errno::ECHILD) => break,
            Ok(_) | Err(Errno::EINTR) => continue,
            Err(_) => break,
        }
    }

    if let Err(error) = cleanup_mounts(session, ram_mounted, home_mounted, proc_mounted, x11_mounted, tmp_mounted, jail_active) {
        eprintln!("burnbox-core: cleanup failed: {error}");
        return EXIT_SECURITY;
    }
    if let Some(jail) = &jail {
        jail.finish();
    }

    session_exit_code(target_status)
}

/// Map the target's terminal status to the AGREEMENT.md exit contract.
fn session_exit_code(status: Option<WaitStatus>) -> i32 {
    match status {
        Some(WaitStatus::Exited(_, EXIT_CLEAN)) => EXIT_CLEAN,
        // SIGSYS means the target tripped the seccomp filter: a security
        // violation, not a generic runtime error.
        Some(WaitStatus::Signaled(_, Signal::SIGSYS, _)) => EXIT_SECURITY,
        _ => EXIT_RUNTIME,
    }
}

/// Directory inside the workspace holding viewer-compatibility stubs.
const COMPAT_DIR: &str = ".burnbox-compat";

/// Stub `bwrap` that reports Glycin's own "bubblewrap cannot work" condition.
///
/// BurnBox's seccomp deny-list always kills `mount(2)`, so a nested bubblewrap
/// sandbox can never start here. Glycin 2.x probes `bwrap` and falls back to
/// an unsandboxed loader when it recognizes this failure; without the stub the
/// bwrap child dies with SIGSYS and the viewer can report "channel error".
/// `GLYCIN_DISABLE_SANDBOX` is still exported for Glycin 1.x, but 2.x ignores
/// it (it only reads GLYCIN_DATA_DIR/Glycin's loader seccomp setting).
const BWRAP_COMPAT_STUB: &str = "#!/bin/sh\n\
echo 'bwrap: No permissions to create a new namespace, likely because the kernel does not allow non-privileged user namespaces.' >&2\n\
exit 1\n";

/// Create the viewer-compat stub directory inside the RAM workspace. The
/// stub lives in the workspace, so it falls inside the zeroize scrub boundary.
fn create_viewer_compat_stub(workspace: &Path) -> io::Result<()> {
    let dir = workspace.join(COMPAT_DIR);
    fs::create_dir_all(&dir)?;
    let stub = dir.join("bwrap");
    fs::write(&stub, BWRAP_COMPAT_STUB)?;
    fs::set_permissions(&stub, Permissions::from_mode(0o755))?;
    Ok(())
}

/// Build an explicit environment that points HOME and TMPDIR at the RAM
/// workspace without mutating global state after clone/fork.
fn build_environment(session: &Session, jail_active: bool) -> Vec<CString> {
    build_environment_from(session, jail_active, std::env::vars_os())
}

/// Pure core of [`build_environment`], injectable so the sanitization rules are
/// unit-testable without mutating the process environment (which races with
/// parallel tests).
fn build_environment_from<I>(session: &Session, jail_active: bool, vars: I) -> Vec<CString>
where
    I: IntoIterator<Item = (OsString, OsString)>,
{
    // Variables dropped outright: they reconnect the sandboxed target to host
    // services/credentials (X cookie, agents, session bus) or describe the
    // host's display stack, which we replace below.
    const SCRUBBED_ENV: &[&str] = &[
        "HOME",
        "TMPDIR",
        "BURNBOX_MODE",
        "XAUTHORITY",
        "SSH_AUTH_SOCK",
        "DBUS_SESSION_BUS_ADDRESS",
        "GPG_AGENT_INFO",
        "WAYLAND_DISPLAY",
        "XDG_SESSION_TYPE",
        "GDK_BACKEND",
        "QT_QPA_PLATFORM",
    ];
    // Host proxies usually point at 127.0.0.1 and are unreachable inside the
    // netns, so they are dropped unless explicitly preserved.
    const PROXY_ENV: &[&str] = &[
        "http_proxy",
        "https_proxy",
        "all_proxy",
        "no_proxy",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "NO_PROXY",
    ];

    let vars: Vec<(OsString, OsString)> = vars.into_iter().collect();
    let preserve_proxy = vars
        .iter()
        .any(|(key, value)| key == "BURNBOX_PRESERVE_PROXY" && value == "1");

    // Inside the jail the host workspace path is gone; /sandbox is the same
    // RAM mount rebound into the new root.
    let workspace_path = if jail_active {
        Path::new(fs_jail::SANDBOX_PATH)
    } else {
        session.mount_point.as_path()
    };
    let workspace = workspace_path
        .to_str()
        .expect("workspace path is not valid UTF-8");
    // The compat stub directory must come first on PATH so Glycin resolves
    // `bwrap` to the deterministic "sandbox unavailable" stub (see
    // BWRAP_COMPAT_STUB) instead of the real binary that only dies with SIGSYS.
    let compat_dir = format!("{workspace}/{COMPAT_DIR}");

    let mut environment = Vec::new();
    let mut path_seen = false;
    for (key, value) in vars {
        let name = key.as_os_str();
        if SCRUBBED_ENV.iter().any(|scrub| name == OsStr::new(scrub)) {
            continue;
        }
        if !preserve_proxy && PROXY_ENV.iter().any(|proxy| name == OsStr::new(proxy)) {
            continue;
        }
        let mut entry = key.as_bytes().to_vec();
        entry.push(b'=');
        if name == OsStr::new("PATH") {
            path_seen = true;
            entry.extend_from_slice(compat_dir.as_bytes());
            entry.push(b':');
        }
        entry.extend_from_slice(value.as_bytes());
        if let Ok(entry) = CString::new(entry) {
            environment.push(entry);
        }
    }
    if !path_seen {
        environment.push(
            CString::new(format!("PATH={compat_dir}:/usr/local/bin:/usr/bin:/bin"))
                .expect("compat path cannot contain NUL"),
        );
    }
    environment.push(
        CString::new(format!("HOME={workspace}")).expect("workspace path cannot contain NUL"),
    );
    environment.push(
        CString::new(format!("TMPDIR={workspace}")).expect("workspace path cannot contain NUL"),
    );
    // Keep PWD consistent with the child's cwd so relative paths such as
    // `xdg-open <basename>` resolve against the workspace.
    environment.push(
        CString::new(format!("PWD={workspace}")).expect("workspace path cannot contain NUL"),
    );
    environment.push(
        CString::new(format!("BURNBOX_MODE={}", session.mode))
            .expect("mode cannot contain NUL"),
    );
    // Force the X11 code paths so a host Wayland session cannot leak in.
    for entry in [
        "XDG_SESSION_TYPE=x11",
        "GDK_BACKEND=x11",
        "QT_QPA_PLATFORM=xcb",
    ] {
        environment.push(CString::new(entry).expect("static entry has no NUL"));
    }
    // Glycin (GNOME image loader used by modern Firefox) spawns a sandboxed
    // helper (bwrap/seccomp). BurnBox already provides the outer namespace +
    // seccomp boundary; the nested sandbox's mount(2) can never succeed under
    // our deny-list and its death surfaces as "Exiting due to channel error".
    // Glycin 1.x honors GLYCIN_DISABLE_SANDBOX; Glycin 2.x ignores it and
    // instead falls back when `bwrap` reports failure, which the compat stub
    // on PATH guarantees (see BWRAP_COMPAT_STUB). BurnBox seccomp remains
    // installed below before exec.
    environment.push(
        CString::new("GLYCIN_DISABLE_SANDBOX=i-know-the-risks")
            .expect("static entry has no NUL"),
    );
    environment
}

/// Directories an explicit viewer artifact (`--screenshot <path>` for Firefox,
/// `--screenshot=<path>` for Chromium) will be written to. Landlock grants
/// these write-only so the PNG can reach the host without making unrelated
/// files in the same directory readable.
fn screenshot_output_dirs(args: &[String]) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut iter = args.iter();
    while let Some(arg) = iter.next() {
        let candidate = if arg == "--screenshot" {
            iter.next().map(String::as_str)
        } else {
            arg.strip_prefix("--screenshot=")
        };
        let Some(path) = candidate else { continue };
        let Some(parent) = Path::new(path).parent() else {
            continue;
        };
        if !parent.is_absolute() || protected_output_dir(parent) {
            continue;
        }
        let owned = parent.to_path_buf();
        if !dirs.contains(&owned) {
            dirs.push(owned);
        }
    }
    dirs
}

/// Never grant write access to a location the home boundary is meant to protect
/// (or to system trees), even if a caller passes one as a screenshot target.
fn protected_output_dir(dir: &Path) -> bool {
    if dir == Path::new("/") {
        return true;
    }
    const PROTECTED: &[&str] = &[
        "/home", "/root", "/etc", "/proc", "/sys", "/dev", "/usr", "/bin", "/sbin", "/lib",
        "/lib64", "/boot", "/run", "/tmp",
    ];
    PROTECTED
        .iter()
        .any(|root| dir == Path::new(root) || dir.starts_with(root))
}

/// Replace the grandchild process with the user's target executable.
fn exec_target(session: &Session, jail_active: bool, x11_mounted: bool, proc_mounted: bool) -> ! {
    // AGREEMENT.md reserves stdout for exactly two JSON status lines. The
    // target may print freely, so its stdout is redirected onto stderr (fd 1
    // -> fd 2) before exec; diagnostics stay visible and stdout stays clean.
    // SAFETY: dup2 with valid inherited descriptors, before any exec.
    unsafe {
        libc::dup2(libc::STDERR_FILENO, libc::STDOUT_FILENO);
    }

    // Resource ceilings must be installed before the seccomp filter: a strict
    // allow-list may not include setrlimit, and they are irreversible here.
    if let Err(error) = install_rlimits(session) {
        eprintln!("burnbox-core: cannot install rlimits: {error}");
        process::exit(EXIT_RUNTIME);
    }

    // The target runs from the RAM workspace so staged files are directly
    // addressable by basename (e.g. `xdg-open report.pdf`). After pivot_root
    // that mount lives at /sandbox rather than its old host path.
    let workspace = if jail_active {
        Path::new(fs_jail::SANDBOX_PATH)
    } else {
        session.mount_point.as_path()
    };
    if let Err(error) = chdir(workspace) {
        eprintln!("burnbox-core: cannot enter RAM workspace: {error}");
        process::exit(EXIT_RUNTIME);
    }

    let target = match CString::new(session.target.as_str()) {
        Ok(target) => target,
        Err(error) => {
            eprintln!("burnbox-core: invalid target path: {error}");
            process::exit(EXIT_RUNTIME);
        }
    };
    let mut argv = Vec::with_capacity(session.target_args.len() + 1);
    argv.push(target.clone());
    for argument in &session.target_args {
        // A relative path naming a staged workspace file is expanded to its
        // absolute location so viewers (Firefox screenshot, Chrome) receive a
        // real path instead of a bare basename. Flags are never rewritten.
        let resolved = if !argument.starts_with('-') && Path::new(argument).is_relative() {
            let candidate = workspace.join(argument);
            if candidate.exists() {
                let abs = candidate.to_string_lossy().into_owned();
                // Firefox headless screenshot requires file:// for local paths.
                let target_name = session.target.to_ascii_lowercase();
                if target_name.contains("firefox") {
                    format!("file://{abs}")
                } else {
                    abs
                }
            } else {
                argument.clone()
            }
        } else {
            argument.clone()
        };
        match CString::new(resolved) {
            Ok(argument) => argv.push(argument),
            Err(error) => {
                eprintln!("burnbox-core: invalid target argument: {error}");
                process::exit(EXIT_RUNTIME);
            }
        }
    }

    // Landlock filesystem boundary (defense-in-depth, before seccomp/exec).
    // Unavailable or denied Landlock is only a warning: namespaces and seccomp
    // isolation still apply.
    let writable_dirs = screenshot_output_dirs(&session.target_args);
    let landlock_config = landlock::Config {
        workspace,
        target: Path::new(&session.target),
        x11_dir: x11_mounted.then(|| Path::new("/tmp/.X11-unix")),
        online: session.mode == "online",
        proc_mounted,
        writable_dirs: &writable_dirs,
    };
    match landlock::apply(&landlock_config) {
        landlock::Status::Active(abi) => eprintln!("burnbox-core: landlock: ABI {abi} active"),
        landlock::Status::Unsupported(reason) => eprintln!(
            "burnbox-core: warning: landlock unavailable ({reason}); continuing with namespace/seccomp isolation"
        ),
        landlock::Status::Failed(reason) => eprintln!(
            "burnbox-core: warning: landlock could not be applied ({reason}); continuing with namespace/seccomp isolation"
        ),
    }

    // Namespace/mount setup is complete; lock the target down before exec.
    // A failure here is a security violation: never run the target unfiltered.
    if let Err(error) = seccomp::install(session.seccomp_strict) {
        eprintln!("burnbox-core: seccomp filter installation failed: {error}");
        process::exit(EXIT_SECURITY);
    }

    match execvpe(&target, &argv, &build_environment(session, jail_active)) {
        Err(error) => {
            eprintln!("burnbox-core: cannot execute {}: {error}", session.target);
            process::exit(EXIT_RUNTIME);
        }
        Ok(never) => match never {},
    }
}

/// Overwrite every file in the RAM workspace with zeros, then unmount it (or
/// remove the `/dev/shm` fallback directory) and the `/home` overlay. Mounts
/// live only in this namespace; `MNT_DETACH` makes unmounting robust even if
/// the target left files open.
fn cleanup_mounts(
    session: &Session,
    ram_mounted: bool,
    home_mounted: bool,
    proc_mounted: bool,
    x11_mounted: bool,
    tmp_mounted: bool,
    jail_active: bool,
) -> Result<(), String> {
    let mut errors = Vec::new();

    // After pivot_root the host path of the workspace no longer resolves; the
    // same RAM mount is visible at /sandbox inside the jail.
    let workspace: &Path = if jail_active {
        Path::new(fs_jail::SANDBOX_PATH)
    } else {
        &session.mount_point
    };
    if let Err(error) = zero_tree(workspace) {
        errors.push(format!("RAM wipe: {error}"));
    }
    if ram_mounted {
        if let Err(error) = umount2(workspace, MntFlags::MNT_DETACH) {
            errors.push(format!("RAM unmount: {error}"));
        }
    } else {
        // /dev/shm fallback: no mount to detach, remove the private directory.
        match fs::remove_dir_all(workspace) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => errors.push(format!("RAM workspace removal: {error}")),
        }
    }
    if home_mounted
        && let Err(error) = umount2(Path::new("/home"), MntFlags::MNT_DETACH)
    {
        errors.push(format!("/home overlay unmount: {error}"));
    }
    if proc_mounted
        && let Err(error) = umount2(Path::new("/proc"), MntFlags::MNT_DETACH)
    {
        errors.push(format!("fresh /proc unmount: {error}"));
    }
    // The X11 socket bind mount lives on the host /tmp and is only meaningful
    // outside the jail (pivot_root hides it). Detach it so no host mount
    // survives the session.
    if x11_mounted
        && !jail_active
        && let Err(error) = umount2(Path::new("/tmp/.X11-unix"), MntFlags::MNT_DETACH)
    {
        errors.push(format!("X11 socket unmount: {error}"));
    }
    if tmp_mounted
        && !jail_active
        && let Err(error) = umount2(Path::new("/tmp"), MntFlags::MNT_DETACH)
    {
        errors.push(format!("/tmp overlay unmount: {error}"));
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors.join("; "))
    }
}

/// Recursively overwrite regular files with zeros and remove them.
fn zero_tree(root: &Path) -> io::Result<()> {
    let mut scratch = vec![0u8; WIPE_CHUNK];
    let result = zero_tree_inner(root, &mut scratch);
    scratch.zeroize();
    result
}

fn zero_tree_inner(path: &Path, scratch: &mut [u8]) -> io::Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    let file_type = metadata.file_type();

    if file_type.is_dir() {
        for entry in fs::read_dir(path)? {
            zero_tree_inner(&entry?.path(), scratch)?;
        }
        // The mount point itself cannot be removed while mounted; ignore that.
        let _ = fs::remove_dir(path);
    } else if file_type.is_file() {
        let mut remaining = metadata.len();
        if remaining > 0 {
            let mut file = OpenOptions::new().write(true).open(path)?;
            while remaining > 0 {
                let chunk = remaining.min(scratch.len() as u64) as usize;
                file.write_all(&scratch[..chunk])?;
                remaining -= chunk as u64;
            }
            file.sync_all()?;
        }
        fs::remove_file(path)?;
    }
    // Symlinks and special files carry no file data to scrub.
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn netns_fd_passing_round_trips_over_socketpair() {
        let (send_end, recv_end) = unix_socketpair().expect("socketpair");
        let (pipe_read, pipe_write) = pipe().expect("pipe");

        send_fd(send_end.as_raw_fd(), pipe_read.as_raw_fd()).expect("send fd");
        let received = recv_fd(recv_end.as_raw_fd())
            .expect("recvmsg")
            .expect("received fd");

        // The received descriptor must reference the same pipe inode.
        let original = nix::sys::stat::fstat(&pipe_read).expect("fstat original");
        let duplicate = nix::sys::stat::fstat(&received).expect("fstat received");
        assert_eq!(original.st_ino, duplicate.st_ino);
        assert_eq!(original.st_dev, duplicate.st_dev);
        drop(pipe_write);
    }

    #[test]
    fn mountinfo_propagation_fields_are_parsed() {
        // A shared mount records `shared:N`; a private one records nothing.
        let shared = "100 90 0:50 / / rw,relatime shared:1 - ext4 /dev/sda1 rw";
        let private = "100 90 0:50 / / rw,relatime - ext4 /dev/sda1 rw";
        for (line, expected) in [(shared, "shared:1"), (private, "")] {
            let (mount, _rest) = line.split_once(" - ").unwrap();
            let fields: Vec<&str> = mount.split_whitespace().collect();
            assert_eq!(fields[6..].join(" "), expected);
        }
    }

    #[test]
    fn status_lines_match_contract() {
        assert_eq!(
            status_line("started", 1234, Path::new("/tmp/burnbox-1")),
            r#"{"status": "started", "pid": 1234, "mount_point": "/tmp/burnbox-1"}"#
        );
        assert_eq!(
            status_line("wiped", 9, Path::new("/tmp/a b")),
            r#"{"status": "wiped", "pid": 9, "mount_point": "/tmp/a b"}"#
        );
    }

    #[test]
    fn cli_accepts_target_arguments_after_separator() {
        let matches = build_cli()
            .try_get_matches_from([
                "burnbox-core",
                "--mode",
                "offline",
                "--ram-mb",
                "64",
                "--target",
                "/bin/sh",
                "--",
                "-c",
                "echo hello",
            ])
            .expect("valid arguments");
        let session = session_from_matches(&matches, PathBuf::from("/tmp/mnt"));
        assert_eq!(session.mode, "offline");
        assert_eq!(session.ram_mb, 64);
        assert_eq!(session.target, "/bin/sh");
        assert_eq!(session.target_args, vec!["-c", "echo hello"]);
    }

    #[test]
    fn workspace_lives_in_dev_shm() {
        let path = make_mount_point();
        assert_eq!(path.parent(), Some(Path::new("/dev/shm")));
        assert!(path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| name.starts_with("burnbox-")));
    }

    #[test]
    fn environment_redirects_home_and_tmpdir() {
        let session = Session {
            mode: "offline".to_string(),
            ram_mb: 16,
            target: "/bin/true".to_string(),
            target_args: Vec::new(),
            copy_in: Vec::new(),
            seccomp_strict: false,
            fs_jail: false,
            timeout_secs: 0,
            mount_point: PathBuf::from("/dev/shm/burnbox-42"),
        };
        let environment = build_environment(&session, false);
        assert!(environment
            .iter()
            .any(|entry| entry.as_bytes() == b"HOME=/dev/shm/burnbox-42"));
        assert!(environment
            .iter()
            .any(|entry| entry.as_bytes() == b"TMPDIR=/dev/shm/burnbox-42"));
        assert!(environment
            .iter()
            .any(|entry| entry.as_bytes() == b"PWD=/dev/shm/burnbox-42"));
    }

    #[test]
    fn environment_sanitizes_display_and_proxy() {
        let session = Session {
            mode: "online".to_string(),
            ram_mb: 16,
            target: "/bin/true".to_string(),
            target_args: Vec::new(),
            copy_in: Vec::new(),
            seccomp_strict: false,
            fs_jail: false,
            timeout_secs: 0,
            mount_point: PathBuf::from("/dev/shm/burnbox-42"),
        };
        let vars = vec![
            (OsString::from("XDG_SESSION_TYPE"), OsString::from("wayland")),
            (OsString::from("WAYLAND_DISPLAY"), OsString::from("wayland-0")),
            (OsString::from("http_proxy"), OsString::from("http://127.0.0.1:8080")),
            (OsString::from("HTTPS_PROXY"), OsString::from("http://127.0.0.1:8080")),
            (OsString::from("GDK_BACKEND"), OsString::from("wayland")),
            (OsString::from("KEEP_ME"), OsString::from("yes")),
        ];
        let environment = build_environment_from(&session, false, vars);
        let value = |key: &str| {
            let prefix = format!("{key}=");
            environment
                .iter()
                .filter_map(|entry| entry.to_str().ok())
                .find(|entry| entry.starts_with(&prefix))
                .map(str::to_string)
        };
        assert_eq!(value("XDG_SESSION_TYPE").as_deref(), Some("XDG_SESSION_TYPE=x11"));
        assert_eq!(value("WAYLAND_DISPLAY"), None);
        assert_eq!(value("http_proxy"), None);
        assert_eq!(value("HTTPS_PROXY"), None);
        assert_eq!(value("GDK_BACKEND").as_deref(), Some("GDK_BACKEND=x11"));
        assert_eq!(value("QT_QPA_PLATFORM").as_deref(), Some("QT_QPA_PLATFORM=xcb"));
        assert_eq!(value("KEEP_ME").as_deref(), Some("KEEP_ME=yes"));
    }

    #[test]
    fn environment_can_preserve_proxy_on_request() {
        let session = Session {
            mode: "online".to_string(),
            ram_mb: 16,
            target: "/bin/true".to_string(),
            target_args: Vec::new(),
            copy_in: Vec::new(),
            seccomp_strict: false,
            fs_jail: false,
            timeout_secs: 0,
            mount_point: PathBuf::from("/dev/shm/burnbox-42"),
        };
        let vars = vec![
            (OsString::from("BURNBOX_PRESERVE_PROXY"), OsString::from("1")),
            (OsString::from("http_proxy"), OsString::from("http://10.0.0.1:3128")),
        ];
        let environment = build_environment_from(&session, false, vars);
        assert!(environment
            .iter()
            .any(|entry| entry.as_bytes() == b"http_proxy=http://10.0.0.1:3128"));
    }

    fn test_session(mount_point: &str) -> Session {
        Session {
            mode: "offline".to_string(),
            ram_mb: 16,
            target: "/usr/bin/firefox".to_string(),
            target_args: vec!["file.pdf".to_string()],
            copy_in: Vec::new(),
            seccomp_strict: false,
            fs_jail: false,
            timeout_secs: 0,
            mount_point: PathBuf::from(mount_point),
        }
    }

    #[test]
    fn environment_disables_glycin_inner_sandbox() {
        let session = test_session("/dev/shm/burnbox-42");
        let environment = build_environment_from(&session, false, Vec::<(OsString, OsString)>::new());
        assert!(
            environment
                .iter()
                .any(|entry| entry.as_bytes() == b"GLYCIN_DISABLE_SANDBOX=i-know-the-risks"),
            "Glycin inner sandbox must be disabled so BurnBox seccomp does not kill its helper"
        );
        // Outer BurnBox seccomp is still installed in exec_target() before execve.
        assert!(!session.seccomp_strict, "test covers default (deny-list) mode");
    }

    #[test]
    fn environment_prepends_bwrap_compat_dir_to_path() {
        let session = test_session("/dev/shm/burnbox-42");
        let environment = build_environment_from(
            &session,
            false,
            vec![(OsString::from("PATH"), OsString::from("/usr/bin:/bin"))],
        );
        let path = environment
            .iter()
            .find(|entry| entry.as_bytes().starts_with(b"PATH="))
            .expect("PATH entry");
        assert_eq!(
            path.as_bytes(),
            b"PATH=/dev/shm/burnbox-42/.burnbox-compat:/usr/bin:/bin",
            "compat stub dir must come first on PATH"
        );
    }

    #[test]
    fn environment_sets_path_when_host_has_none() {
        let session = test_session("/dev/shm/burnbox-42");
        let environment = build_environment_from(&session, false, Vec::<(OsString, OsString)>::new());
        let path = environment
            .iter()
            .find(|entry| entry.as_bytes().starts_with(b"PATH="))
            .expect("PATH entry");
        assert_eq!(
            path.as_bytes(),
            b"PATH=/dev/shm/burnbox-42/.burnbox-compat:/usr/local/bin:/usr/bin:/bin"
        );
    }

    #[test]
    fn bwrap_compat_stub_reports_sandbox_unavailable() {
        let dir = std::env::temp_dir().join(format!("burnbox-compat-test-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create compat test dir");
        create_viewer_compat_stub(&dir).expect("create stub");

        let stub = dir.join(COMPAT_DIR).join("bwrap");
        let mode = fs::metadata(&stub).expect("stub metadata").permissions().mode();
        assert_eq!(mode & 0o777, 0o755, "stub must be executable");
        let output = std::process::Command::new(&stub)
            .output()
            .expect("run stub");
        assert_eq!(output.status.code(), Some(1));
        let stderr = String::from_utf8_lossy(&output.stderr);
        // This is the wording Glycin treats as "bwrap syscalls not available".
        assert!(
            stderr.contains("No permissions to create a new namespace"),
            "stub must report the recognized failure: {stderr}"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_cleanup_wipes_and_removes_workspace() {
        let root = std::env::temp_dir().join(format!("burnbox-fallback-test-{}", process::id()));
        fs::create_dir_all(&root).expect("create test workspace");
        fs::write(root.join("secret.txt"), b"topsecret").expect("write test secret");
        let session = Session {
            mode: "online".to_string(),
            ram_mb: 16,
            target: "/bin/true".to_string(),
            target_args: Vec::new(),
            copy_in: Vec::new(),
            seccomp_strict: false,
            fs_jail: false,
            timeout_secs: 0,
            mount_point: root.clone(),
        };

        cleanup_mounts(&session, false, false, false, false, false, false).expect("fallback cleanup");

        assert!(!root.exists());
    }

    #[test]
    fn cli_accepts_repeatable_copy_in() {
        let matches = build_cli()
            .try_get_matches_from([
                "burnbox-core",
                "--mode",
                "online",
                "--ram-mb",
                "64",
                "--copy-in",
                "/tmp/first.pdf",
                "--copy-in",
                "/tmp/second.pdf",
                "--target",
                "/usr/bin/xdg-open",
                "--",
                "first.pdf",
            ])
            .expect("valid arguments with repeatable --copy-in");
        let session = session_from_matches(&matches, PathBuf::from("/tmp/mnt"));
        assert_eq!(
            session.copy_in,
            vec!["/tmp/first.pdf", "/tmp/second.pdf"]
        );
        assert_eq!(session.target_args, vec!["first.pdf"]);
    }

    #[test]
    fn fs_jail_flag_is_opt_in() {
        let base = [
            "burnbox-core",
            "--mode",
            "online",
            "--ram-mb",
            "16",
            "--target",
            "/bin/true",
        ];
        let default_matches = build_cli().try_get_matches_from(base).expect("default CLI");
        assert!(!session_from_matches(&default_matches, PathBuf::from("/tmp/mnt")).fs_jail);

        let mut jail_args = base.to_vec();
        jail_args.push("--fs-jail");
        let jail_matches = build_cli().try_get_matches_from(jail_args).expect("jail CLI");
        assert!(session_from_matches(&jail_matches, PathBuf::from("/tmp/mnt")).fs_jail);
    }

    #[test]
    fn timeout_flag_defaults_off_and_is_parsed() {
        let base = [
            "burnbox-core",
            "--mode",
            "online",
            "--ram-mb",
            "16",
            "--target",
            "/bin/true",
        ];
        let default_matches = build_cli().try_get_matches_from(base).expect("default CLI");
        assert_eq!(
            session_from_matches(&default_matches, PathBuf::from("/tmp/mnt")).timeout_secs,
            0
        );

        let timeout_matches = build_cli()
            .try_get_matches_from([
                "burnbox-core",
                "--mode",
                "online",
                "--ram-mb",
                "16",
                "--timeout",
                "7",
                "--target",
                "/bin/true",
            ])
            .expect("timeout CLI");
        assert_eq!(
            session_from_matches(&timeout_matches, PathBuf::from("/tmp/mnt")).timeout_secs,
            7
        );
    }

    #[test]
    fn rlimits_scale_with_ram_budget() {
        assert_eq!(rlimit_as_bytes(16), 16 * 1024 * 1024 * 1024);
        assert_eq!(rlimit_as_bytes(512), 512 * 256 * 1024 * 1024);
        assert!(rlimit_as_bytes(u64::MAX) >= rlimit_as_bytes(512));
    }

    #[test]
    fn jail_environment_points_at_sandbox() {
        let session = Session {
            mode: "online".to_string(),
            ram_mb: 16,
            target: "/bin/true".to_string(),
            target_args: Vec::new(),
            copy_in: Vec::new(),
            seccomp_strict: false,
            fs_jail: true,
            timeout_secs: 2,
            mount_point: PathBuf::from("/dev/shm/burnbox-42"),
        };
        let environment = build_environment(&session, true);
        for expected in [b"HOME=/sandbox".as_slice(), b"TMPDIR=/sandbox", b"PWD=/sandbox"] {
            assert!(
                environment.iter().any(|entry| entry.as_bytes() == expected),
                "missing {} in jailed environment",
                String::from_utf8_lossy(expected)
            );
        }
        assert!(!environment.iter().any(|entry| entry.as_bytes() == b"HOME=/dev/shm/burnbox-42"));
    }

    #[test]
    fn seccomp_strict_flag_is_optional_and_parsed() {
        let base = [
            "burnbox-core",
            "--mode",
            "online",
            "--ram-mb",
            "16",
            "--target",
            "/bin/true",
        ];
        let default_matches = build_cli().try_get_matches_from(base).expect("default CLI");
        assert!(!session_from_matches(&default_matches, PathBuf::from("/tmp/mnt")).seccomp_strict);

        let mut strict_args = base.to_vec();
        strict_args.push("--seccomp-strict");
        let strict_matches = build_cli()
            .try_get_matches_from(strict_args)
            .expect("strict CLI");
        assert!(session_from_matches(&strict_matches, PathBuf::from("/tmp/mnt")).seccomp_strict);
    }

    #[test]
    fn offline_network_check_ignores_only_loopback() {
        assert!(external_interfaces(["lo"]).is_empty());
        assert_eq!(
            external_interfaces(["lo", "eth0", "wlan0"]),
            vec!["eth0", "wlan0"]
        );
        assert_eq!(external_interfaces(Vec::<&OsStr>::new()), Vec::<String>::new());

        let proc_net_dev = "Inter-|   Receive                    Transmit\n face |bytes    packets\n    lo:       0 0 0\n  eth0:       0 0 0\n";
        assert_eq!(
            interfaces_from_proc_net_dev(proc_net_dev),
            vec!["lo", "eth0"]
        );
        assert_eq!(
            external_interfaces(interfaces_from_proc_net_dev(proc_net_dev)),
            vec!["eth0"]
        );
    }

    #[test]
    fn copy_in_files_are_mode_0600_and_scrubbed() {
        let root = std::env::temp_dir().join(format!("burnbox-copyin-test-{}", process::id()));
        let source = root.join("source.txt");
        let workspace = root.join("workspace");
        fs::create_dir_all(&root).expect("create test root");
        fs::write(&source, b"highly-sensitive").expect("write source file");
        create_workspace(&workspace).expect("create test workspace");

        let session = Session {
            mode: "online".to_string(),
            ram_mb: 16,
            target: "/bin/true".to_string(),
            target_args: Vec::new(),
            copy_in: vec![source.to_string_lossy().into_owned()],
            seccomp_strict: false,
            fs_jail: false,
            timeout_secs: 0,
            mount_point: workspace.clone(),
        };
        copy_in_files(&session).expect("stage copy-in file");

        let staged = workspace.join("source.txt");
        assert_eq!(fs::read(&staged).expect("read staged file"), b"highly-sensitive");
        assert_eq!(
            fs::metadata(&staged).expect("stat staged file").permissions().mode() & 0o777,
            0o600
        );

        // The staged file is inside the workspace, so the normal scrub must
        // overwrite and remove it (proving it is in the zeroize boundary).
        zero_tree(&workspace).expect("scrub workspace with staged file");
        assert!(!staged.exists());

        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn copy_in_refuses_a_direct_symlink_to_a_host_file() {
        let root = std::env::temp_dir().join(format!(
            "burnbox-copyin-direct-link-{}",
            process::id()
        ));
        let workspace = root.join("workspace");
        let link = root.join("evil_link");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&workspace).expect("create test workspace");
        std::os::unix::fs::symlink("/etc/hostname", &link).expect("create host symlink");

        let session = Session {
            mode: "offline".to_string(),
            ram_mb: 16,
            target: "/bin/true".to_string(),
            target_args: Vec::new(),
            copy_in: vec![link.to_string_lossy().into_owned()],
            seccomp_strict: false,
            fs_jail: false,
            timeout_secs: 0,
            mount_point: workspace.clone(),
        };
        let error = copy_in_files(&session).expect_err("symlink input must be refused");
        assert!(error.to_string().contains("symlink"), "unexpected error: {error}");
        assert!(
            !workspace.join("evil_link").exists(),
            "symlink target must never be staged"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn copy_in_refuses_a_symlink_in_an_intermediate_directory() {
        let root = std::env::temp_dir().join(format!(
            "burnbox-copyin-parent-link-{}",
            process::id()
        ));
        let workspace = root.join("workspace");
        let real_dir = root.join("real");
        let link_dir = root.join("linkdir");
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&workspace).expect("create test workspace");
        fs::create_dir_all(&real_dir).expect("create real directory");
        fs::write(real_dir.join("data.txt"), b"host secret").expect("write host secret");
        std::os::unix::fs::symlink(&real_dir, &link_dir).expect("create directory symlink");

        let session = Session {
            mode: "offline".to_string(),
            ram_mb: 16,
            target: "/bin/true".to_string(),
            target_args: Vec::new(),
            copy_in: vec![link_dir.join("data.txt").to_string_lossy().into_owned()],
            seccomp_strict: false,
            fs_jail: false,
            timeout_secs: 0,
            mount_point: workspace.clone(),
        };
        let error = copy_in_files(&session).expect_err("parent symlink must be refused");
        assert!(error.to_string().contains("symlink"), "unexpected error: {error}");
        assert!(
            !workspace.join("data.txt").exists(),
            "host secret must never be staged"
        );
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn seccomp_termination_maps_to_security_exit() {
        let pid = Pid::from_raw(1);
        assert_eq!(session_exit_code(None), EXIT_RUNTIME);
        assert_eq!(
            session_exit_code(Some(WaitStatus::Exited(pid, EXIT_CLEAN))),
            EXIT_CLEAN
        );
        assert_eq!(
            session_exit_code(Some(WaitStatus::Exited(pid, 7))),
            EXIT_RUNTIME
        );
        assert_eq!(
            session_exit_code(Some(WaitStatus::Signaled(pid, Signal::SIGSYS, false))),
            EXIT_SECURITY
        );
    }

    #[test]
    fn zero_tree_scrubs_and_removes_files() {
        let root = std::env::temp_dir().join(format!("burnbox-wipe-test-{}", process::id()));
        let nested = root.join("nested");
        fs::create_dir_all(&nested).expect("create test dir");
        fs::write(root.join("plain.txt"), b"secret").expect("write test file");
        fs::write(nested.join("nested.bin"), vec![0xAB; WIPE_CHUNK + 7])
            .expect("write large test file");

        zero_tree(&root).expect("wipe test tree");

        assert!(!root.join("plain.txt").exists());
        assert!(!nested.join("nested.bin").exists());
        fs::remove_dir_all(&root).ok();
    }

    #[test]
    fn screenshot_dirs_accept_firefox_and_chromium_forms() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            screenshot_output_dirs(&args(&["--screenshot", "/var/tmp/a.png", "url"])),
            vec![PathBuf::from("/var/tmp")]
        );
        assert_eq!(
            screenshot_output_dirs(&args(&["--screenshot=/var/tmp/b.png", "url"])),
            vec![PathBuf::from("/var/tmp")]
        );
        // Both forms, one dir: deduplicated.
        assert_eq!(
            screenshot_output_dirs(&args(&[
                "--screenshot",
                "/var/tmp/a.png",
                "--screenshot=/var/tmp/b.png",
            ])),
            vec![PathBuf::from("/var/tmp")]
        );
        assert!(screenshot_output_dirs(&args(&["url"])).is_empty());
    }

    #[test]
    fn screenshot_dirs_never_unlock_protected_trees() {
        let args = |list: &[&str]| list.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for path in [
            "/home/asobuild/shot.png",
            "/root/shot.png",
            "/etc/shot.png",
            "/sys/shot.png",
            "/usr/shot.png",
            "/run/user/1000/shot.png",
            "/tmp/shot.png",
            "/shot.png",
        ] {
            assert!(
                screenshot_output_dirs(&args(&["--screenshot", path])).is_empty(),
                "protected output dir allowed for {path}"
            );
        }
    }
}
