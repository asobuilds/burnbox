# Inter-Agent Agreement & Interface Contract

## 1. CLI Contract Between Go (Orchestrator) and Rust (`sandbox-core`)
Both agents agree to strictly adhere to this CLI interface so Go and Rust can be developed concurrently without breaking integration:

- **Binary Name:** `burnbox-core` (compiled to `./bin/burnbox-core`)
- **Invocation Syntax:**
  `burnbox-core --mode <offline|online> --ram-mb <size> --target <executable_path> [--] [target_args...]`
- **Exit Codes:**
  - `0`: Session ended cleanly and `tmpfs` memory was zeroed/unmounted.
  - `1`: General runtime error.
  - `2`: Namespace/sandbox setup failure (`CLONE_NEWUSER` / `tmpfs` error).
  - `3`: Security violation or Seccomp termination.
- **Standard Output (JSON status lines on startup and teardown):**
  `{"status": "started", "pid": <int>, "mount_point": "<path>"}`
  `{"status": "wiped", "pid": <int>, "mount_point": "<path>"}`

## 2. Active File Locks (Update Before Editing Shared Files)

| Agent | Locked Path | Task Description | Status |
| :--- | :--- | :--- | :--- |
| Agent A — OpenCode | `sandbox-core/**` | Rust sandbox core: userns/mount/pid namespaces, tmpfs RAM dir, /home hiding, JSON status lines, wipe on exit | LOCKED |
| Agent B — Gemini CLI | `cmd/**`, `internal/**`, `go.mod` | Orchestrator: CLI implementation, input validation, burnbox-core spawning, SIGINT handling | LOCKED |

## 3. Change Proposals
*(If an agent needs to alter the CLI contract above, log the proposal here and wait for confirmation before changing implementation.)*

## Amendment v1.1 (2026-11-23) — Milestone 3
- New OPTIONAL flag: `--copy-in <host_path>` (repeatable). burnbox-core copies the file
  into the workspace root (basename preserved, mode 0600) AFTER workspace setup and
  BEFORE exec. Copied files fall inside the zeroize-scrub boundary. Child cwd = workspace.
- `--target` MUST be an executable path. Viewers/URLs are passed as args after `--`.
  Correct shapes:
    --target /usr/bin/firefox -- --no-remote --profile "$HOME" <url>
    --target xdg-open -- <basename-of-copied-in-file>
- JSON stdout contract unchanged (2 lines, exact order).

## Amendment v1.2 (2026-12-15) — Release/packaging alignment (no CLI change)
- Target environment contract (set by burnbox-core before exec, additionally
  scrubbing `XAUTHORITY`, `SSH_AUTH_SOCK`, `DBUS_SESSION_BUS_ADDRESS`,
  `GPG_AGENT_INFO`, `WAYLAND_DISPLAY` and host proxy variables unless
  `BURNBOX_PRESERVE_PROXY=1`):
    `XDG_SESSION_TYPE=x11`, `GDK_BACKEND=x11`, `QT_QPA_PLATFORM=xcb`,
    `GLYCIN_DISABLE_SANDBOX=i-know-the-risks` (Glycin's nested sandbox conflicts
    with BurnBox seccomp; the outer BurnBox filter is still installed). Glycin 2.x
    ignores that variable, so the core also prepends a workspace `bwrap` compat
    stub to `PATH`; the nested sandbox can never start because `mount(2)` is denied.
- Host prerequisite: on Ubuntu 24.04+ with
  `kernel.apparmor_restrict_unprivileged_userns=1`, the packaged AppArmor profile
  (`packaging/apparmor/burnbox-core`) must be installed and reloaded for mounts,
  X11 re-attachment and nsfs access:
    sudo install -m 0644 packaging/apparmor/burnbox-core /etc/apparmor.d/burnbox-core
    sudo apparmor_parser -r /etc/apparmor.d/burnbox-core
  The `.deb` postinst does this automatically. Without it the core degrades to
  the documented `/dev/shm` fallback (warnings on stderr, never a hard failure).
- Version remains single-sourced in `internal/version/version.go` (1.0.2); no
  `-ldflags` injection is permitted, and release/CI fail on drift.

## Amendment v1.3 (2026-12-16) — Minimal AppArmor userns profile (no CLI change)
-Ubuntu 24.04+/26.04 defaults to `kernel.apparmor_restrict_unprivileged_userns=1`.
- The supported configuration is the shipped minimal *unconfined* userns profile
- `packaging/apparmor/burnbox-core`:
     abi <abi/4.0>,
     include <tunables/global>

     profile burnbox-core /home/*/**/burnbox-core flags=(unconfined) {
       userns,
     }
- It attaches to `burnbox-core` under `/home/*/**` (repository and
- `~/.local/bin` installs). A confined/enforcing profile is future work and is
- not active; the shipped profile is unconfined, not complain/enforce.
- The profile is included in the tarball (`packaging/apparmor/burnbox-core`)
- and `.deb` (`/etc/apparmor.d/burnbox-core`). `install.sh` prints the exact
- reload commands when it cannot load the profile itself (no root/no
- passwordless sudo), and the `.deb` postinst reloads it on install:
     sudo install -m 0644 packaging/apparmor/burnbox-core /etc/apparmor.d/burnbox-core
     sudo apparmor_parser -r /etc/apparmor.d/burnbox-core
- `scripts/verify_apparmor.sh` checks `/etc/apparmor.d/burnbox-core` against the
- source and prints the reload commands; as root it reloads and verifies the
- loaded profile. `burnbox doctor` adds a 9th check, `AppArmor profile
- attachment`: it runs a quick `userns_create` probe against `burnbox-core` and
- checks `aa-status`/securityfs and `dmesg` when readable. Without root it prints
- a clear `verify manually` instruction; a denied tmpfs mount fails with the
- exact reload commands.
- Without the profile the v1.2 fallback remains: the core degrades to `/dev/shm`
- with warnings on stderr (never a silent failure).
+ Ubuntu 24.04+/26.04 defaults to `kernel.apparmor_restrict_unprivileged_userns=1`.
+ The supported configuration is the shipped minimal *unconfined* userns profile
+ `packaging/apparmor/burnbox-core`:
+
+ ```
+ abi <abi/4.0>,
+ include <tunables/global>
+
+ profile burnbox-core /home/*/**/burnbox-core flags=(unconfined) {
+   userns,
+ }
+ ```
+
+ It attaches to `burnbox-core` under `/home/*/**` (repository and
+ `~/.local/bin` installs). A confined/enforcing profile is future work and is
+ not active; the shipped profile is unconfined, not complain/enforce.
+ The profile is included in the tarball (`packaging/apparmor/burnbox-core`)
+ and `.deb` (`/etc/apparmor.d/burnbox-core`). `install.sh` prints the exact
+ reload commands when it cannot load the profile itself (no root/no
+ passwordless sudo), and the `.deb` postinst reloads it on install:
+
+ ```
+ sudo install -m 0644 packaging/apparmor/burnbox-core /etc/apparmor.d/burnbox-core
+ sudo apparmor_parser -r /etc/apparmor.d/burnbox-core
+ ```
+
+ `scripts/verify_apparmor.sh` checks `/etc/apparmor.d/burnbox-core` against the
+ source and prints the reload commands; as root it reloads and verifies the
+ loaded profile. `burnbox doctor` adds a 9th check, `AppArmor profile
+ attachment`: it runs a quick `userns_create` probe against `burnbox-core` and
+ checks `aa-status`/securityfs and `dmesg` when readable. Without root it prints
+ a clear `verify manually` instruction; a denied tmpfs mount fails with the
+ exact reload commands.
+ Without the profile the v1.2 fallback remains: the core degrades to `/dev/shm`
+ with warnings on stderr (never a silent failure).
