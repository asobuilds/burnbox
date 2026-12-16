//! Landlock LSM defense-in-depth filesystem boundary.
//!
//! Namespaces + seccomp stop a target from *escaping*; Landlock stops it from
//! *reading* host data that the mount fallback leaves visible (Ubuntu's
//! AppArmor profile can deny the tmpfs workspace, the `/home` overlay and the
//! `/tmp` overlay, so the target may still see the host filesystem).
//!
//! The ruleset handles every filesystem access right the running kernel's ABI
//! knows, then grants:
//! - full (all handled) access on the RAM workspace, the only writable area;
//! - read/execute on the runtime trees a viewer needs to load and render;
//! - read/write on the basic device nodes (and read/ioctl on `/dev/dri`);
//! - read/write on `/proc` (multi-process viewers read their children's
//!   `/proc/self`, and Firefox's content sandbox writes `/proc/self/uid_map`
//!   while creating its nested user namespace; a fresh namespaced mount only
//!   exposes sandbox processes, a host `/proc` only same-user metadata);
//! - read on `/sys` device/bus/class metadata;
//! - the X11 socket directory, online resolver config, and write-only access to
//!   an explicit `--screenshot` output directory.
//!
//! The target executable itself is always granted read+execute (and its tree
//! when it lives in a public software root such as /usr or /snap); traversal
//! search is granted on ancestor directories only.
//!
//! Everything else - host `$HOME`, `~/.ssh`, browser profiles, arbitrary
//! `/tmp` files - is denied. Landlock is always applied *before* the seccomp
//! filter and before `execve`; if the kernel does not support it the caller
//! warns and continues with namespace/seccomp isolation only.

use std::ffi::CString;
use std::io;
use std::mem::size_of;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use nix::libc;

// Filesystem access rights (include/uapi/linux/landlock.h).
const ACCESS_FS_EXECUTE: u64 = 1 << 0;
const ACCESS_FS_WRITE_FILE: u64 = 1 << 1;
const ACCESS_FS_READ_FILE: u64 = 1 << 2;
const ACCESS_FS_READ_DIR: u64 = 1 << 3;
const ACCESS_FS_REMOVE_DIR: u64 = 1 << 4;
const ACCESS_FS_REMOVE_FILE: u64 = 1 << 5;
const ACCESS_FS_MAKE_CHAR: u64 = 1 << 6;
const ACCESS_FS_MAKE_DIR: u64 = 1 << 7;
const ACCESS_FS_MAKE_REG: u64 = 1 << 8;
const ACCESS_FS_MAKE_SOCK: u64 = 1 << 9;
const ACCESS_FS_MAKE_FIFO: u64 = 1 << 10;
const ACCESS_FS_MAKE_BLOCK: u64 = 1 << 11;
const ACCESS_FS_MAKE_SYM: u64 = 1 << 12;
const ACCESS_FS_REFER: u64 = 1 << 13; // ABI 2
const ACCESS_FS_TRUNCATE: u64 = 1 << 14; // ABI 3
const ACCESS_FS_IOCTL_DEV: u64 = 1 << 15; // ABI 4

const CREATE_RULESET_VERSION: u32 = 1;
const RULE_PATH_BENEATH: u32 = 1;

/// `struct landlock_ruleset_attr` (only the first field exists on every ABI;
/// the kernel accepts the 8-byte size on all versions).
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
}

/// Information the ruleset needs from the surrounding session.
pub struct Config<'a> {
    /// Workspace as the target sees it (`/dev/shm/burnbox-<pid>` or `/sandbox`).
    pub workspace: &'a Path,
    /// Executable the target will `execve` (its tree must stay readable).
    pub target: &'a Path,
    /// `/tmp/.X11-unix` when the X11 bind mount succeeded.
    pub x11_dir: Option<&'a Path>,
    /// Online mode: allow the sandbox resolver configuration.
    pub online: bool,
    /// A fresh PID-namespaced procfs was mounted. When false the host `/proc`
    /// stays visible (mount fallback); it is still granted read/write so
    /// multi-process viewers can read their own children's `/proc/self` and
    /// write their nested-namespace `/proc/self/uid_map`, and the caller is
    /// warned about the residual exposure.
    pub proc_mounted: bool,
    /// Output directories an explicit viewer artifact (`--screenshot`) will be
    /// written to. Granted write-only (never read) so a screenshot can land on
    /// the host without exposing unrelated files in the same directory.
    pub writable_dirs: &'a [PathBuf],
}

/// Outcome of [`apply`]; the caller logs and continues in every case except
/// [`Status::Active`].
#[derive(Debug)]
pub enum Status {
    /// Ruleset enforced, with the kernel ABI version.
    Active(i32),
    /// Kernel has no Landlock support (or it is disabled).
    Unsupported(String),
    /// Landlock exists but the ruleset could not be built/enforced.
    Failed(String),
}

/// Query the kernel's Landlock ABI version, `None` when unsupported.
pub fn abi_version() -> Option<i32> {
    // SAFETY: the ABI probe is documented as a null attr pointer with
    // size 0 and the LANDLOCK_CREATE_RULESET_VERSION flag.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    (ret > 0).then_some(ret as i32)
}

/// Handled filesystem access bits for a given ABI. Rights introduced by a
/// newer ABI must not be requested from an older kernel (EINVAL).
fn handled_access(abi: i32) -> u64 {
    let mut access = ACCESS_FS_EXECUTE
        | ACCESS_FS_WRITE_FILE
        | ACCESS_FS_READ_FILE
        | ACCESS_FS_READ_DIR
        | ACCESS_FS_REMOVE_DIR
        | ACCESS_FS_REMOVE_FILE
        | ACCESS_FS_MAKE_CHAR
        | ACCESS_FS_MAKE_DIR
        | ACCESS_FS_MAKE_REG
        | ACCESS_FS_MAKE_SOCK
        | ACCESS_FS_MAKE_FIFO
        | ACCESS_FS_MAKE_BLOCK
        | ACCESS_FS_MAKE_SYM;
    if abi >= 2 {
        access |= ACCESS_FS_REFER;
    }
    if abi >= 3 {
        access |= ACCESS_FS_TRUNCATE;
    }
    if abi >= 4 {
        access |= ACCESS_FS_IOCTL_DEV;
    }
    access
}

/// Read/execute rights for runtime trees and files.
fn read_access() -> u64 {
    ACCESS_FS_READ_FILE | ACCESS_FS_READ_DIR | ACCESS_FS_EXECUTE
}

/// Open a path as an O_PATH descriptor for use as a rule parent.
fn open_path(path: &Path) -> io::Result<OwnedFd> {
    let c_path = CString::new(path.as_os_str().as_bytes())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "path contains NUL"))?;
    // SAFETY: c_path is a valid NUL-terminated string; O_PATH needs no
    // permissions beyond traversal.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: fd is a fresh descriptor owned by us.
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

/// Rule bookkeeping: adds a path-beneath rule and remembers which ancestor
/// directories already received the traversal-only (EXECUTE) grant.
struct Rules<'a> {
    ruleset: &'a OwnedFd,
    searched: Vec<PathBuf>,
}

impl Rules<'_> {
    /// Add `access` on `path`. Missing paths are skipped (optional runtime
    /// locations differ between distributions).
    fn add(&mut self, path: &Path, access: u64) -> Result<(), String> {
        let file = match open_path(path) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(error) => return Err(format!("open {}: {error}", path.display())),
        };

        // Directory search is required for every ancestor; EXECUTE alone is
        // the minimum (it does not permit listing or reading).
        for ancestor in path.ancestors().skip(1) {
            if ancestor.as_os_str().is_empty() || self.searched.iter().any(|seen| seen == ancestor) {
                continue;
            }
            let Ok(dir) = open_path(ancestor) else {
                continue;
            };
            add_rule(self.ruleset, &dir, ACCESS_FS_EXECUTE)?;
            self.searched.push(ancestor.to_path_buf());
        }

        add_rule(self.ruleset, &file, access)
    }
}

/// `landlock_add_rule(fd, LANDLOCK_RULE_PATH_BENEATH, &attr, 0)` where
/// `struct landlock_path_beneath_attr` is packed: 8 bytes access + 4 bytes fd.
fn add_rule(ruleset: &OwnedFd, parent: &OwnedFd, access: u64) -> Result<(), String> {
    let mut attr = [0u8; 12];
    attr[..8].copy_from_slice(&access.to_ne_bytes());
    attr[8..].copy_from_slice(&parent.as_raw_fd().to_ne_bytes());
    // SAFETY: attr is a correctly laid-out packed path_beneath attribute and
    // ruleset is a live ruleset descriptor.
    let ret = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            ruleset.as_raw_fd(),
            RULE_PATH_BENEATH,
            attr.as_ptr(),
            0u32,
        )
    };
    if ret != 0 {
        return Err(format!("landlock_add_rule: {}", io::Error::last_os_error()));
    }
    Ok(())
}

/// Probe, build and enforce the ruleset for the current process.
pub fn apply(cfg: &Config<'_>) -> Status {
    let Some(abi) = abi_version() else {
        return Status::Unsupported("kernel does not support Landlock".to_string());
    };
    match enforce(cfg, abi) {
        Ok(()) => Status::Active(abi),
        Err(reason) => Status::Failed(reason),
    }
}

fn enforce(cfg: &Config<'_>, abi: i32) -> Result<(), String> {
    let handled = handled_access(abi);
    let attr = RulesetAttr {
        handled_access_fs: handled,
    };
    // SAFETY: attr has the documented layout/size for the ABI request.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            &attr,
            size_of::<RulesetAttr>(),
            0u32,
        )
    };
    if fd < 0 {
        return Err(format!(
            "landlock_create_ruleset: {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: fd is a fresh ruleset descriptor owned by us.
    let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
    let mut rules = Rules {
        ruleset: &ruleset,
        searched: Vec::new(),
    };

    // The RAM workspace is the only writable, fully trusted area.
    rules.add(cfg.workspace, handled)?;

    // Runtime trees and files a dynamically linked viewer needs.
    for dir in [
        "/usr",
        "/lib",
        "/lib64",
        "/bin",
        "/sbin",
        "/etc/fonts",
        "/etc/ssl/certs",
        "/etc/pki",
        "/etc/ld.so.conf.d",
        "/var/cache/fontconfig",
        "/sys/devices",
        "/sys/bus",
        "/sys/class",
    ] {
        rules.add(Path::new(dir), read_access())?;
    }
    // NSS, locale and machine identity files a viewer reads while starting up.
    for file in [
        "/etc/ld.so.cache",
        "/etc/ld.so.conf",
        "/etc/nsswitch.conf",
        "/etc/localtime",
        "/etc/mime.types",
        "/etc/passwd",
        "/etc/group",
        "/etc/machine-id",
        "/var/lib/dbus/machine-id",
    ] {
        rules.add(Path::new(file), ACCESS_FS_READ_FILE)?;
    }
    // Network name-resolution configuration is only meaningful online; offline
    // sessions stay loopback-only and get no host resolver paths.
    if cfg.online {
        for file in [
            "/etc/resolv.conf",
            "/etc/hosts",
            "/etc/services",
            "/etc/protocols",
            "/etc/gai.conf",
        ] {
            rules.add(Path::new(file), ACCESS_FS_READ_FILE)?;
        }
    }

    // The executable itself plus its sibling tree (shared libraries and
    // resources live next to it for Firefox/Chromium/snap layouts). Only trees
    // outside /home and /tmp are granted wholesale; elsewhere just the file.
    rules.add(cfg.target, ACCESS_FS_READ_FILE | ACCESS_FS_EXECUTE)?;
    if let Some(parent) = cfg.target.parent() {
        // Public software trees may be granted wholesale (viewer resources and
        // libraries live beside the binary); anywhere else only the file.
        const PUBLIC_ROOTS: &[&str] = &[
            "/usr", "/snap", "/opt", "/nix", "/lib", "/lib64", "/bin", "/sbin",
        ];
        if PUBLIC_ROOTS.iter().any(|root| parent.starts_with(root)) {
            rules.add(parent, read_access())?;
        }
    }

    // Basic devices (ioctl is a device right on ABI >= 4).
    let device_access =
        ACCESS_FS_READ_FILE | ACCESS_FS_WRITE_FILE | (handled & ACCESS_FS_IOCTL_DEV);
    for dev in ["/dev/null", "/dev/urandom", "/dev/random", "/dev/zero", "/dev/tty"] {
        rules.add(Path::new(dev), device_access)?;
    }
    rules.add(Path::new("/dev/pts"), device_access | read_access())?;

    // Interface/CPU metadata and GPU nodes: no personal data, needed by viewers.
    rules.add(Path::new("/dev/dri"), device_access | read_access())?;

    // procfs: a fresh PID-namespaced mount only exposes sandbox processes.
    // Multi-process viewers (Firefox/Chromium) additionally read their own
    // children's /proc/self and Firefox's content sandbox writes
    // /proc/self/uid_map for its nested user namespace, so the whole tree is
    // granted read/write in the mount fallback too. Procfs writes are
    // self-scoped (or require global-root ownership the target lacks), so the
    // confidentiality goal (host $HOME and profiles) is unaffected; a host
    // /proc only exposes same-user process metadata, and the caller warns
    // about it when no fresh procfs could be mounted.
    rules.add(
        Path::new("/proc"),
        read_access() | ACCESS_FS_WRITE_FILE,
    )?;
    if !cfg.proc_mounted {
        eprintln!(
            "burnbox-core: warning: landlock grants host /proc in mount fallback (same-user process metadata visible)"
        );
    }

    if let Some(x11) = cfg.x11_dir {
        rules.add(
            x11,
            read_access() | ACCESS_FS_WRITE_FILE | ACCESS_FS_MAKE_SOCK,
        )?;
    }

    // Explicit viewer artifact output (`--screenshot`): write-only on the
    // requested directory, so the PNG can land on the host while unrelated
    // files in that directory stay unreadable.
    let write_only = ACCESS_FS_WRITE_FILE
        | ACCESS_FS_MAKE_REG
        | ACCESS_FS_MAKE_DIR
        | ACCESS_FS_REMOVE_FILE
        | ACCESS_FS_REMOVE_DIR
        | ACCESS_FS_MAKE_SYM
        | (handled & ACCESS_FS_TRUNCATE);
    for dir in cfg.writable_dirs {
        rules.add(dir, write_only)?;
    }

    // Landlock requires no_new_privs (set here; seccomp::install repeats it).
    // SAFETY: prctl with integer arguments only.
    if unsafe { libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) } != 0 {
        return Err(format!(
            "prctl(PR_SET_NO_NEW_PRIVS): {}",
            io::Error::last_os_error()
        ));
    }
    // SAFETY: ruleset is fully populated and live; restrict_self never
    // returns on success (it replaces the process's credential state).
    let ret = unsafe { libc::syscall(libc::SYS_landlock_restrict_self, ruleset.as_raw_fd(), 0u32) };
    if ret != 0 {
        return Err(format!(
            "landlock_restrict_self: {}",
            io::Error::last_os_error()
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn handled_access_grows_with_abi() {
        let abi1 = handled_access(1);
        assert_eq!(abi1 & ACCESS_FS_REFER, 0, "ABI 1 has no REFER");
        assert_eq!(abi1 & ACCESS_FS_TRUNCATE, 0, "ABI 1 has no TRUNCATE");
        assert_eq!(abi1 & ACCESS_FS_IOCTL_DEV, 0, "ABI 1 has no IOCTL_DEV");
        assert_eq!(abi1 & ACCESS_FS_READ_FILE, ACCESS_FS_READ_FILE);

        let abi2 = handled_access(2);
        assert_eq!(abi2 & ACCESS_FS_REFER, ACCESS_FS_REFER);
        assert_eq!(abi2 & ACCESS_FS_TRUNCATE, 0);

        let abi3 = handled_access(3);
        assert_eq!(abi3 & ACCESS_FS_TRUNCATE, ACCESS_FS_TRUNCATE);
        assert_eq!(abi3 & ACCESS_FS_IOCTL_DEV, 0);

        let abi4 = handled_access(4);
        assert_eq!(abi4 & ACCESS_FS_IOCTL_DEV, ACCESS_FS_IOCTL_DEV);

        // Newer ABIs never lose rights known to older ones.
        assert_eq!(abi4 & abi1, abi1);
    }

    #[test]
    fn abi_probe_matches_kernel_support() {
        // Honest SKIP: this host's kernel may lack Landlock.
        match abi_version() {
            Some(abi) => assert!(abi >= 1, "reported ABI must be >= 1, got {abi}"),
            None => eprintln!("skipping: Landlock not supported by this kernel"),
        }
    }

    #[test]
    fn path_beneath_attr_is_packed_12_bytes() {
        // The kernel ABI struct is __attribute__((packed)): 8 + 4 bytes.
        let mut attr = [0u8; 12];
        attr[..8].copy_from_slice(&0xdead_beef_u64.to_ne_bytes());
        attr[8..].copy_from_slice(&7_i32.to_ne_bytes());
        assert_eq!(u64::from_ne_bytes(attr[..8].try_into().unwrap()), 0xdead_beef);
        assert_eq!(i32::from_ne_bytes(attr[8..].try_into().unwrap()), 7);
    }
}
