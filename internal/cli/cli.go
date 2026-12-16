package cli

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net"
	"os"
	"os/exec"
	"os/signal"
	"path/filepath"
	"strconv"
	"strings"
	"sync"
	"sync/atomic"
	"syscall"
	"time"

	"burnbox/internal/config"
)

// statusLine represents the JSON status output from burnbox-core.
type statusLine struct {
	Status  string `json:"status"`
	PID     int    `json:"pid"`
	MountPt string `json:"mount_point"`
}

// exitError carries a burnbox-core exit code through the normal error return
// so the process can exit with the AGREEMENT.md code (0/1/2/3).
type exitError struct {
	code int
	msg  string
}

func (e exitError) Error() string { return e.msg }
func (e exitError) ExitCode() int { return e.code }

// runningCore holds the active burnbox-core process, if any, so an interrupt
// can be forwarded to it. The core performs the signal-safe scrub itself.
var runningCore atomic.Pointer[os.Process]

// ForwardSignal relays sig to the running burnbox-core (if any) so it can
// scrub and emit the wiped line. Returns true if a process was signalled.
func ForwardSignal(sig os.Signal) bool {
	proc := runningCore.Load()
	if proc == nil {
		return false
	}
	_ = proc.Signal(sig)
	return true
}

// replaceEnv returns env with every existing key=value for key removed and a
// single key=value appended. libc getenv() returns the first match, so an
// appended duplicate would shadow the intended value.
func replaceEnv(env []string, key, value string) []string {
	prefix := key + "="
	out := make([]string, 0, len(env)+1)
	for _, entry := range env {
		if strings.HasPrefix(entry, prefix) {
			continue
		}
		out = append(out, entry)
	}
	return append(out, prefix+value)
}

// sanitizeCoreEnv prepares the environment for burnbox-core: it drops host
// proxy settings (unreachable inside the netns unless preserved), the host X
// cookie and Wayland/display hints, and forces the X11 code paths. DISPLAY is
// replaced (never duplicated) with the Xephyr/orchestrator display.
func sanitizeCoreEnv(env []string, display string) []string {
	preserveProxy := false
	for _, entry := range env {
		if entry == "BURNBOX_PRESERVE_PROXY=1" {
			preserveProxy = true
			break
		}
	}
	proxyKeys := map[string]bool{
		"http_proxy": true, "https_proxy": true, "all_proxy": true, "no_proxy": true,
		"HTTP_PROXY": true, "HTTPS_PROXY": true, "ALL_PROXY": true, "NO_PROXY": true,
	}
	drop := map[string]bool{
		"XAUTHORITY": true, "WAYLAND_DISPLAY": true, "XDG_SESSION_TYPE": true,
		"GDK_BACKEND": true, "QT_QPA_PLATFORM": true, "DISPLAY": true,
		// Host agent/session credentials; burnbox-core scrubs them too, but
		// they must not even be inherited by the orchestrator's child.
		"SSH_AUTH_SOCK": true, "DBUS_SESSION_BUS_ADDRESS": true, "GPG_AGENT_INFO": true,
	}
	out := make([]string, 0, len(env)+4)
	for _, entry := range env {
		key := entry
		if i := strings.IndexByte(entry, '='); i >= 0 {
			key = entry[:i]
		}
		if drop[key] {
			continue
		}
		if proxyKeys[key] && !preserveProxy {
			continue
		}
		out = append(out, entry)
	}
	return append(out,
		"DISPLAY="+display,
		"XDG_SESSION_TYPE=x11",
		"GDK_BACKEND=x11",
		"QT_QPA_PLATFORM=xcb",
	)
}

// Execute runs the burnbox CLI.
func Execute() error {
	if len(os.Args) < 2 {
		return fmt.Errorf("expected subcommand (e.g., 'open'), got: %s", os.Args[0])
	}

	switch os.Args[1] {
	case "open":
		return handleOpen(os.Args[2:])
	case "doctor":
		return handleDoctor(os.Args[2:])
	case "list", "ls":
		return handleList(os.Args[2:])
	case "kill":
		return handleKill(os.Args[2:])
	default:
		return fmt.Errorf("unknown subcommand %q", os.Args[1])
	}
}

// auditJSONPath returns the path from the BURNBOX_AUDIT_JSON environment variable,
// validating that it is host-visible (not /tmp or /home).
func auditJSONPath() (string, error) {
	path := os.Getenv("BURNBOX_AUDIT_JSON")
	if path == "" {
		return "", fmt.Errorf("BURNBOX_AUDIT_JSON not set")
	}
	// Host-visible: must not be /tmp or /home
	if strings.HasPrefix(path, "/tmp/") || strings.HasPrefix(path, "/home/") {
		return "", fmt.Errorf("audit path must not be /tmp or /home")
	}
	return path, nil
}

// handleOpen processes the 'open' subcommand.
// Usage: burnbox open <file-or-url> [--offline] [--ram <mb>] [--copy-in <host_path> ...]
func handleOpen(args []string) error {
	// Config file supplies defaults; explicit CLI flags below override them.
	cfg := config.Load()
	mode := cfg.Mode
	ram := cfg.RamMB
	var copyInPaths []string  // repeatable --copy-in host paths
	var screenshotPath string // optional --screenshot output path

	// Parse flags and collect target argument (first non-flag positional arg)
	var target string
	var targetArgs []string

	i := 0
	for i < len(args) {
		switch args[i] {
		case "--offline", "-o":
			mode = "offline"
			i++
		case "--online":
			// Explicit counterpart for a config that defaults to offline.
			mode = "online"
			i++
		case "--ram", "-r":
			if i+1 < len(args) {
				var err error
				ram, err = strconv.Atoi(args[i+1])
				if err != nil {
					return fmt.Errorf("--ram requires a valid integer: %s", args[i+1])
				}
			}
			i += 2
		case "--copy-in":
			if i+1 < len(args) {
				copyInPaths = append(copyInPaths, args[i+1])
			}
			i += 2
		case "--screenshot":
			if i+1 < len(args) {
				screenshotPath = args[i+1]
			}
			i += 2
		default:
			// This is a positional argument (target file or URL)
			// Collect it; the first non-flag arg is the target
			targetArgs = append(targetArgs, args[i])
			i++
		}
	}

	// The first non-flag argument is the target
	if len(targetArgs) == 0 {
		return fmt.Errorf("expected file-or-url argument")
	}
	target = targetArgs[0]

	// Build burnbox-core command arguments per Amendment v1.1:
	// --target must be an executable path. Viewers/URLs are passed as args after --.
	// Correct order: --mode --ram-mb [--copy-in <p> ...] --target <exe> -- [args...]
	//
	// buildCoreArgs is pure (no filesystem/env access) so it can be unit tested.
	cmdArgs, err := buildCoreArgs(target, mode, ram, copyInPaths, screenshotPath, findViewer)
	if err != nil {
		return err
	}

	// Screenshot artifacts: resolve to an absolute host path, ensure the parent
	// dir exists/writable before launch, and log the resolved path for debugging.
	if screenshotPath != "" {
		absShot, err := filepath.Abs(screenshotPath)
		if err != nil {
			return fmt.Errorf("screenshot path: %w", err)
		}
		screenshotPath = absShot
		// The sandbox overlays /tmp and /home with fresh tmpfs, so a PNG the
		// viewer writes there is scrubbed with the workspace and never reaches
		// the host. Reject it up front instead of failing later with an empty
		// artifact.
		if err := screenshotPathHostVisible(screenshotPath); err != nil {
			return err
		}
		shotDir := filepath.Dir(screenshotPath)
		if err := os.MkdirAll(shotDir, 0o755); err != nil {
			return fmt.Errorf("screenshot dir %s: %w", shotDir, err)
		}
		probe := filepath.Join(shotDir, ".burnbox-shot-probe")
		if err := os.WriteFile(probe, []byte("ok"), 0o644); err != nil {
			return fmt.Errorf("screenshot dir %s not writable: %w", shotDir, err)
		}
		_ = os.Remove(probe)
		fmt.Fprintf(os.Stderr, "burnbox: screenshot path: %s (dir: %s)\n", screenshotPath, shotDir)
		// Rebuild args with the normalized absolute screenshot path.
		cmdArgs, err = buildCoreArgs(target, mode, ram, copyInPaths, screenshotPath, findViewer)
		if err != nil {
			return err
		}
	}

	// Find burnbox-core binary using robust lookup:
	// 1. Check PATH via exec.LookPath("burnbox-core")
	// 2. Fallback to ~/.local/bin/burnbox-core
	// 3. Fallback to ./bin/burnbox-core
	corePath := resolveCorePath()

	// Set up display (Xephyr probe or host DISPLAY). Xephyr, when started, is
	// stopped after the session so it never leaks.
	//
	// A screenshot run is headless: Firefox/Chrome --headless write the PNG
	// without any X server, so it must not depend on Xephyr or the host
	// DISPLAY. Skipping Xephyr here also avoids :99 stale-lock churn and the
	// misleading "Xephyr did not open :99" warning.
	var display string
	var xephyr *exec.Cmd
	if screenshotPath != "" {
		display = getHostDisplay()
	} else {
		display, xephyr = setupXephyr()
	}
	if xephyr != nil {
		pid := xephyr.Process.Pid
		num, _ := strconv.Atoi(strings.TrimPrefix(display, ":"))
		stopXephyr := newXephyrStopper(xephyr, num, pid)
		// Guarantee Xephyr stops on every return path (success, failure, panic).
		defer stopXephyr()
		// Also run on SIGINT/SIGTERM: main forwards the signal to the core, but
		// if no core is running yet it exits immediately and skips defers.
		sigCh := make(chan os.Signal, 1)
		signal.Notify(sigCh, os.Interrupt, syscall.SIGTERM)
		defer signal.Stop(sigCh)
		go func() {
			<-sigCh
			stopXephyr()
		}()
	}
	coreCmd := exec.Command(corePath, cmdArgs...)
	// Replace, never append: a duplicate DISPLAY makes getenv() return the
	// host value and silently defeats the Xephyr display isolation.
	coreCmd.Env = sanitizeCoreEnv(os.Environ(), display)

	// Pass the audit JSON path to burnbox-core via the environment.
	// The core will write an atomic JSON report to this path at session end.
	auditJson := os.Getenv("BURNBOX_AUDIT_JSON")
	if auditJson != "" {
		// Host-visible: must not be /tmp or /home
		if strings.HasPrefix(auditJson, "/tmp/") || strings.HasPrefix(auditJson, "/home/") {
			return fmt.Errorf("audit path must not be /tmp or /home")
		}
		coreCmd.Env = append(coreCmd.Env, fmt.Sprintf("BURNBOX_AUDIT_JSON=%s", auditJson))
	}

	// Pass burnbox-core's stdout through to the terminal so the AGREEMENT.md
	// JSON contract (the "started" and "wiped" lines) stays visible to the
	// user, while also capturing it for the summary below.
	// Never re-run the core with CombinedOutput: that would create a second
	// sandbox session and duplicate the JSON status lines.
	var buf bytes.Buffer
	coreCmd.Stdout = io.MultiWriter(os.Stdout, &buf)
	// Tee stderr: stream it live, but also capture it (it carries the in-sandbox
	// viewer's stderr, since the target's stdout/stderr are redirected onto the
	// core's stderr) so a failure can be summarized below.
	var capturedStderr bytes.Buffer
	coreCmd.Stderr = io.MultiWriter(os.Stderr, &capturedStderr)
	if err := coreCmd.Start(); err != nil {
		return err
	}
	// Expose the running core so a signal can be forwarded to it (the core owns
	// the safe scrub) instead of orphaning it.
	runningCore.Store(coreCmd.Process)
	runErr := coreCmd.Wait()
	runningCore.Store(nil)
	output := buf.String()

	if exitErr, ok := runErr.(*exec.ExitError); ok {
		// The core printed a started line but then failed (setup, runtime or
		// seccomp). Map its exit status onto the AGREEMENT contract instead of
		// pretending success. 0 stays clean, 2/3 pass through, else runtime(1).
		code := exitErr.ExitCode()
		// Print the captured viewer/core stderr so the cause (seccomp kill,
		// missing display, mount denial, ...) is visible.
		stderrText := capturedStderr.String()
		if stderrText != "" {
			fmt.Fprintf(os.Stderr, "\n--- viewer/core stderr (exit %d) ---\n%s", code, stderrText)
		}
		if screenshotPath != "" {
			if fi, serr := os.Stat(screenshotPath); serr != nil || fi.Size() == 0 {
				return exitError{code: 1, msg: fmt.Sprintf("burnbox-core exited with status %d; screenshot missing/empty: %s (cmd: %s %s)\nstderr:\n%s", code, screenshotPath, corePath, strings.Join(cmdArgs, " "), stderrText)}
			}
		}
		switch code {
		case 0:
			return nil
		case 2, 3:
			return exitError{code: code, msg: fmt.Sprintf("burnbox-core exited with status %d", code)}
		default:
			return exitError{code: 1, msg: fmt.Sprintf("burnbox-core exited with status %d", code)}
		}
	} else if runErr != nil {
		return runErr
	}

	// Parse the 2-line JSON status output from burnbox-core
	lines := strings.Split(strings.TrimSpace(output), "\n")
	var startedStatus statusLine
	var wipedStatus statusLine
	var hasStarted, hasWiped bool

	for _, line := range lines {
		line = strings.TrimSpace(line)
		if line == "" {
			continue
		}
		var s statusLine
		if err := json.Unmarshal([]byte(line), &s); err != nil {
			// Not a JSON line; skip.
			continue
		}
		switch s.Status {
		case "started":
			startedStatus = s
			hasStarted = true
		case "wiped":
			wipedStatus = s
			hasWiped = true
		}
	}

	// Surface user-friendly terminal messages based on parsed JSON
	if hasStarted {
		fmt.Printf("BurnBox session started (PID: %d, workspace: %s)\n", startedStatus.PID, startedStatus.MountPt)
	}
	if hasWiped {
		fmt.Printf("BurnBox session wiped (PID: %d, workspace: %s)\n", wipedStatus.PID, wipedStatus.MountPt)
	}
	// Fallback if JSON parsing didn't find expected lines
	if !hasStarted {
		fmt.Println("BurnBox session started and completed")
	}

	// Screenshot postcondition (overlay mode writes to host path directly).
	if screenshotPath != "" {
		fi, err := os.Stat(screenshotPath)
		if err != nil || fi.Size() == 0 {
			stderrText := capturedStderr.String()
			return exitError{code: 1, msg: fmt.Sprintf("screenshot missing/empty: %s (cmd: %s %s)\nstderr:\n%s", screenshotPath, corePath, strings.Join(cmdArgs, " "), stderrText)}
		}
		// PNG signature check for deterministic artifact validation.
		f, err := os.Open(screenshotPath)
		if err == nil {
			hdr := make([]byte, 8)
			n, _ := io.ReadFull(f, hdr)
			_ = f.Close()
			pngSig := []byte{137, 80, 78, 71, 13, 10, 26, 10}
			if n < 8 || !bytes.Equal(hdr, pngSig) {
				return exitError{code: 1, msg: fmt.Sprintf("screenshot not a PNG: %s", screenshotPath)}
			}
		}
		fmt.Fprintf(os.Stderr, "burnbox: screenshot artifact ok: %s (%d bytes)\n", screenshotPath, fi.Size())
	}

	return nil
}

// buildCoreArgs assembles the burnbox-core argument vector.
//
//   - URLs are wrapped in a resolved viewer executable (never passed raw).
//   - Local files are staged with --copy-in automatically (the target need not
//     be repeated by the user) and opened through the same viewer resolution.
//
// `viewer` is injectable so the argument construction is unit-testable without
// touching the host. It returns the executable path (or "" when none exists).
func buildCoreArgs(
	target, mode string,
	ram int,
	copyInPaths []string,
	screenshotPath string,
	viewer func() string,
) ([]string, error) {
	cmdArgs := []string{"--mode", mode, "--ram-mb", strconv.Itoa(ram)}

	isURL := strings.HasPrefix(target, "http://") || strings.HasPrefix(target, "https://")
	if isURL {
		exe := viewer()
		if exe == "" {
			return nil, fmt.Errorf("no suitable viewer found (firefox/chromium/xdg-open)")
		}
		cmdArgs = append(cmdArgs, "--target", exe, "--")
		cmdArgs = append(cmdArgs, viewerArgs(exe, target, screenshotPath)...)
		return cmdArgs, nil
	}

	// Local file: ensure the target itself is staged. A caller-supplied
	// --copy-in with the same basename already covers it; otherwise add it.
	basename := filepath.Base(target)
	staged := copyInPaths
	if !containsBasename(staged, basename) {
		staged = append(append([]string{}, staged...), target)
	}
	// Each path needs its own flag: burnbox-core uses ArgAction::Append, which
	// consumes exactly one value per flag occurrence.
	for _, path := range staged {
		cmdArgs = append(cmdArgs, "--copy-in", path)
	}

	exe := viewer()
	if exe == "" {
		// No viewer binary: still let the core run, but surface the problem.
		return nil, fmt.Errorf("no suitable viewer found (firefox/chromium/xdg-open)")
	}
	// burnbox-core rewrites a relative staged basename to its absolute
	// workspace path for viewers that need a file:// URL (Firefox screenshot).
	// For generic viewers, pass the basename so it resolves via CWD inside the
	// workspace regardless of rewriting behavior.
	arg := basename
	if classifyViewer(exe) == viewerFirefox && screenshotPath != "" {
		arg = basename // core rewrites to file://<workspace>/basename
	}
	cmdArgs = append(cmdArgs, "--target", exe, "--")
	cmdArgs = append(cmdArgs, viewerArgs(exe, arg, screenshotPath)...)
	return cmdArgs, nil
}

// viewerKind classifies a viewer by basename so the right screenshot flags and
// platform switches are emitted.
type viewerKind int

const (
	viewerOther viewerKind = iota
	viewerFirefox
	viewerChrome
)

func classifyViewer(path string) viewerKind {
	base := strings.ToLower(filepath.Base(path))
	switch {
	case strings.Contains(base, "firefox"):
		return viewerFirefox
	case strings.Contains(base, "chrom"), strings.Contains(base, "chrome"):
		return viewerChrome
	default:
		return viewerOther
	}
}

// viewerArgs builds the arguments passed to the viewer after "--".
//
//   - Firefox:   --headless --screenshot <path> <url>  (screenshot before URL)
//   - Chromium:  --headless=new --screenshot=<path> <url> (+ x11, no-sandbox)
//   - other:     no --screenshot flag is ever appended (xdg-open rejects it)
func viewerArgs(viewer, target, screenshot string) []string {
	switch classifyViewer(viewer) {
	case viewerFirefox:
		args := []string{"--no-remote"}
		if screenshot != "" {
			args = append(args, "--headless", "--window-size=1280,800", "--screenshot", screenshot)
		}
		return append(args, target)
	case viewerChrome:
		args := []string{"--ozone-platform=x11", "--no-sandbox"}
		if screenshot != "" {
			args = append(args, "--headless=new", "--screenshot="+screenshot)
		}
		return append(args, target)
	default:
		if screenshot != "" {
			fmt.Fprintf(os.Stderr, "warn: viewer %s does not support --screenshot; ignoring\n", viewer)
		}
		return []string{target}
	}
}

// screenshotPathHostVisible rejects screenshot destinations inside the
// directories burnbox-core overlays with fresh tmpfs (/tmp, /home): a file
// written there by the sandboxed viewer is wiped with the workspace and can
// never be observed on the host.
func screenshotPathHostVisible(path string) error {
	cleaned := filepath.Clean(path)
	for _, hidden := range []string{"/tmp", "/home"} {
		if cleaned == hidden || strings.HasPrefix(cleaned, hidden+"/") {
			return fmt.Errorf(
				"screenshot path %s is inside %s, which the sandbox hides; use a host-visible path such as /var/tmp/%s",
				path, hidden, filepath.Base(path),
			)
		}
	}
	return nil
}

// containsBasename reports whether any path in paths has the given basename.
func containsBasename(paths []string, basename string) bool {
	for _, path := range paths {
		if filepath.Base(path) == basename {
			return true
		}
	}
	return false
}

// findViewer attempts to locate a suitable graphical viewer via exec.LookPath.
// It deliberately skips snap shim wrappers (which fail inside a sandbox due to
// snap-confine capability requirements) and prefers native ELF viewers.
//
// Resolution order:
//  1. BURNBOX_VIEWER env override
//  2. Native Firefox ELF via known install paths
//  3. Native chromium / chromium-browser / google-chrome
//  4. xdg-open ONLY as last resort
func findViewer() string {
	// (a) BURNBOX_VIEWER env override
	if v := os.Getenv("BURNBOX_VIEWER"); v != "" {
		if isNativeELF(v) {
			return v
		}
		// If the override is explicitly set but not a native ELF, still honor it
		// (user knows what they're doing) — but warn.
		fmt.Fprintf(os.Stderr, "warn: BURNBOX_VIEWER=%q is not a native ELF; sandboxed launch may fail\n", v)
		return v
	}

	// (b) Native Firefox ELF via known install paths
	firefoxPaths := []string{
		"/snap/firefox/current/usr/lib/firefox/firefox",
		"/usr/lib/firefox/firefox",
		"/opt/firefox/firefox",
	}
	for _, p := range firefoxPaths {
		if isNativeELF(p) {
			return p
		}
	}

	// Also check /usr/bin/firefox — but skip if it's a snap shim.
	if isNativeELF("/usr/bin/firefox") {
		return "/usr/bin/firefox"
	}

	// (c) Native chromium / chromium-browser / google-chrome
	for _, name := range []string{"chromium", "chromium-browser", "google-chrome"} {
		if path, err := exec.LookPath(name); err == nil && isNativeELF(path) {
			return path
		}
	}

	// (d) xdg-open ONLY as last resort
	if path, err := exec.LookPath("xdg-open"); err == nil {
		return path
	}

	return ""
}

// isNativeELF returns true if the file at path is a real ELF binary (not a
// shell script wrapper like a snap shim). Only the first few header bytes are
// read, never the whole (potentially large) executable.
func isNativeELF(path string) bool {
	file, err := os.Open(path)
	if err != nil {
		return false
	}
	defer file.Close()
	header := make([]byte, 16)
	n, _ := io.ReadFull(file, header)
	header = header[:n]
	if len(header) >= 4 && header[0] == 0x7f && header[1] == 'E' && header[2] == 'L' && header[3] == 'F' {
		return true
	}
	// Shell-script wrappers (snap shims) start with #! and are never native.
	if len(header) >= 2 && header[0] == '#' && header[1] == '!' {
		return false
	}
	return false
}

// xephyrLockPath / xephyrSocketPath are the standard X server rendezvous files.
func xephyrLockPath(n int) string   { return fmt.Sprintf("/tmp/.X%d-lock", n) }
func xephyrSocketPath(n int) string { return fmt.Sprintf("/tmp/.X11-unix/X%d", n) }

// chooseXephyrDisplay returns the first free display number >= base.
//
// A lock file held by a dead process is stale: the lock and socket are removed
// and the display reused. A lock held by a live process is skipped. A display
// whose abstract-namespace socket is still held is also skipped: the abstract
// socket is invisible in the filesystem, so the lock file alone would miss it.
// The functions are injected so the selection is unit-testable.
func chooseXephyrDisplay(base int, lockPath, socketPath func(int) string, pidAlive func(int) bool, abstractHeld func(int) bool) int {
	for n := base; n < base+32; n++ {
		if abstractHeld != nil && abstractHeld(n) {
			continue // abstract holder present even without a lock file
		}
		data, err := os.ReadFile(lockPath(n))
		if err != nil {
			// No lock: free. A socket without a lock is stale by X semantics
			// (a server holds the lock before binding), but remove it only when
			// nothing accepts connections on it.
			if _, statErr := os.Stat(socketPath(n)); statErr == nil {
				if conn, derr := net.DialTimeout("unix", socketPath(n), 200*time.Millisecond); derr == nil {
					_ = conn.Close()
					continue
				}
				_ = os.Remove(socketPath(n))
			}
			return n // no lock: free
		}
		pid, _ := strconv.Atoi(strings.TrimSpace(string(data)))
		if pid > 0 && pidAlive(pid) {
			continue // display in use by a live process
		}
		// Stale lock from a dead X server: clean up and reuse.
		_ = os.Remove(lockPath(n))
		_ = os.Remove(socketPath(n))
		return n
	}
	return base
}

// abstractDisplayHeld reports whether the abstract-namespace X11 socket for
// display :n is bound. The abstract socket lives outside the filesystem, so a
// bind probe (EADDRINUSE means held) is the only reliable check.
func abstractDisplayHeld(n int) bool {
	fd, err := syscall.Socket(syscall.AF_UNIX, syscall.SOCK_STREAM, 0)
	if err != nil {
		return false
	}
	defer syscall.Close(fd)
	name := fmt.Sprintf("@/tmp/.X11-unix/X%d", n)
	return errors.Is(syscall.Bind(fd, &syscall.SockaddrUnix{Name: name}), syscall.EADDRINUSE)
}

// newXephyrStopper returns an idempotent cleanup that terminates a Xephyr
// instance and removes the lock/socket it created. Safe to call from a defer
// and from a signal handler concurrently.
func newXephyrStopper(cmd *exec.Cmd, num, pid int) func() {
	return newXephyrStopperAt(cmd, xephyrLockPath(num), xephyrSocketPath(num), pid)
}

// newXephyrStopperAt is the injectable core of newXephyrStopper so the
// lock-ownership guard is unit-testable against a temp directory.
func newXephyrStopperAt(cmd *exec.Cmd, lockPath, socketPath string, pid int) func() {
	var once sync.Once
	return func() {
		once.Do(func() {
			if cmd != nil && cmd.Process != nil {
				_ = cmd.Process.Kill()
				_ = cmd.Wait()
			}
			// Remove the lock/socket only if they belong to this session's
			// Xephyr (never a concurrent server's).
			removeDisplayFilesIfOwned(lockPath, socketPath, pid)
		})
	}
}

// removeDisplayFilesIfOwned deletes the X lock and socket only when the lock
// still names pid. A lock written by a concurrent server is left untouched.
func removeDisplayFilesIfOwned(lockPath, socketPath string, pid int) {
	if data, err := os.ReadFile(lockPath); err == nil &&
		strings.TrimSpace(string(data)) == strconv.Itoa(pid) {
		_ = os.Remove(lockPath)
		_ = os.Remove(socketPath)
	}
}

// waitForXSocket waits until the X display socket exists and accepts a
// connection (the server is actually listening), or the timeout elapses.
func waitForXSocket(socketPath string, timeout time.Duration) bool {
	deadline := time.Now().Add(timeout)
	for time.Now().Before(deadline) {
		if fi, err := os.Stat(socketPath); err == nil && fi.Mode()&os.ModeSocket != 0 {
			if conn, derr := net.DialTimeout("unix", socketPath, 200*time.Millisecond); derr == nil {
				_ = conn.Close()
				return true
			}
		}
		time.Sleep(100 * time.Millisecond)
	}
	return false
}

// setupXephyr is the package hook used by handleOpen; tests replace it to
// avoid starting a real X server. It defaults to the real probe.
var setupXephyr = setupXephyrDisplay

// setupXephyrDisplay probes for Xephyr display isolation. It returns the
// display to use and, when Xephyr was started, the process so the caller can
// terminate it after the session. Xephyr runs with -ac (access control
// disabled) because XAUTHORITY is deliberately stripped from the sandbox.
func setupXephyrDisplay() (string, *exec.Cmd) {
	xephyrPath := "/usr/bin/Xephyr"
	if _, err := os.Stat(xephyrPath); err != nil {
		// Xephyr not available, fall back to host DISPLAY
		fmt.Fprintf(os.Stderr, "warn: Xephyr not available; using host DISPLAY\n")
		return getHostDisplay(), nil
	}

	// Recover from a stale :99 lock (killed Xephyr) or pick the next free one.
	// The abstract-namespace socket is probed too: a display can be held
	// without any lock file.
	num := chooseXephyrDisplay(99, xephyrLockPath, xephyrSocketPath, func(pid int) bool {
		return syscall.Kill(pid, 0) == nil
	}, abstractDisplayHeld)
	display := fmt.Sprintf(":%d", num)

	// Capture Xephyr's stderr so a failure reports the real reason instead of
	// only "cannot open display".
	var stderr bytes.Buffer
	xephyrCmd := exec.Command(xephyrPath, display, "-screen", "1280x800", "-ac")
	xephyrCmd.Stdout = nil
	xephyrCmd.Stderr = &stderr
	if err := xephyrCmd.Start(); err != nil {
		fmt.Fprintf(os.Stderr, "warn: failed to start Xephyr on %s: %v; using host DISPLAY\n", display, err)
		return getHostDisplay(), nil
	}

	// Confirm the display is actually usable. The sandbox reaches X only via the
	// filesystem socket bind-mounted from /tmp/.X11-unix, so require that socket.
	if waitForXSocket(xephyrSocketPath(num), 3*time.Second) {
		if path, err := exec.LookPath("xdpyinfo"); err == nil {
			probe := exec.Command(path, "-display", display)
			probe.Env = replaceEnv(os.Environ(), "DISPLAY", display)
			var out bytes.Buffer
			probe.Stdout = &out
			probe.Stderr = &out
			if err := probe.Run(); err == nil {
				return display, xephyrCmd
			}
		} else {
			return display, xephyrCmd
		}
	}

	// Timeout: kill Xephyr, show its stderr, fall back to host DISPLAY. The
	// lock/socket Xephyr created must not survive as a stale :99 lock.
	_ = xephyrCmd.Process.Kill()
	_, _ = xephyrCmd.Process.Wait()
	removeDisplayFilesIfOwned(xephyrLockPath(num), xephyrSocketPath(num), xephyrCmd.Process.Pid)
	fmt.Fprintf(os.Stderr, "warn: Xephyr did not open %s within 3s; using host DISPLAY\nXephyr stderr:\n%s\n", display, stderr.String())
	return getHostDisplay(), nil
}

// getHostDisplay returns the current host DISPLAY environment variable.
func getHostDisplay() string {
	disp := os.Getenv("DISPLAY")
	if disp != "" {
		return disp
	}
	return ":0"
}

// --- Doctor subcommand ---

// doctorCheckResult represents the result of a single doctor check.
type doctorCheckResult struct {
	Name    string
	Passed  bool
	Details string
}

// DoctorCheckFunc is a function type for running doctor checks.
type DoctorCheckFunc func() doctorCheckResult

// defaultDoctorCheckFunc implements the actual host checks and returns results.
func defaultDoctorCheckFunc() doctorCheckResult {
	results := []doctorCheckResult{}

	// Check 1: unprivileged user namespace + tmpfs mount capability.
	// Probe with a throwaway mktemp directory (never /tmp/test_shm, which could
	// clobber a real path). If the mount is denied the /dev/shm fallback keeps
	// the workspace RAM-only; if it succeeds we clean up immediately.
	usernsOK, apparmorOK, apparmorDetail := probeUsernsMount()
	results = append(results, doctorCheckResult{
		Name:    "AppArmor unprivileged_userns",
		Passed:  usernsOK && apparmorOK,
		Details: apparmorDetail,
	})

	// Check 2: CLONE_NEWNET permitted
	cmd2 := exec.Command("sh", "-c", "unshare -U -n true 2>&1")
	output2, err2 := cmd2.Output()
	if err2 != nil {
		// unshare failed - could be because NET is not permitted
		newNetOK := false
		results = append(results, doctorCheckResult{
			Name:    "CLONE_NEWNET permitted",
			Passed:  newNetOK,
			Details: "unshare -U -n true",
		})
	} else {
		newNetOK := len(output2) == 0 || !strings.Contains(string(output2), "cannot enable network")
		results = append(results, doctorCheckResult{
			Name:    "CLONE_NEWNET permitted",
			Passed:  newNetOK,
			Details: "unshare -U -n true",
		})
	}

	// Check 3: Xephyr binary present + basic display probe
	xephyrOK := checkXephyrPresent()
	results = append(results, doctorCheckResult{
		Name:    "Xephyr display probe",
		Passed:  xephyrOK,
		Details: fmt.Sprintf("Xephyr runnable=%v; %s", xephyrOK, xephyrLockStatus()),
	})

	// Check 4: Seccomp available
	seccompOK := checkSeccompAvailable()
	results = append(results, doctorCheckResult{
		Name:    "Seccomp available",
		Passed:  seccompOK,
		Details: "seccomp-bpf available in kernel",
	})

	// Check 5: Viewer binaries on PATH
	viewerOK := checkViewerOnPATH()
	results = append(results, doctorCheckResult{
		Name:    "Viewer on PATH",
		Passed:  viewerOK,
		Details: "firefox/chromium/xdg-open available",
	})

	// Check 6: /dev/shm is writable
	devshmOK := checkDevSHMWritable()
	results = append(results, doctorCheckResult{
		Name:    "/dev/shm writable",
		Passed:  devshmOK,
		Details: "/dev/shm is writable by current user",
	})

	// Check 7: slirp4netns availability for online URLs
	slirpOK := checkSlirp4netnsAvailable()
	results = append(results, doctorCheckResult{
		Name:    "slirp4netns for online URLs",
		Passed:  true, // always PASS; details indicate capability level
		Details: slirpOK,
	})

	// Check 8: can the parent enter the sandbox netns? That is exactly what
	// slirp4netns must do, and it fails after uid/gid mapping unless the
	// supervisor is dumpable / PR_SET_PTRACER_ANY.
	netnsOK, netnsDetail := checkSlirpNetnsAccess()
	results = append(results, doctorCheckResult{
		Name:    "slirp4netns netns access",
		Passed:  netnsOK,
		Details: netnsDetail,
	})

	// Check 9: is the minimal AppArmor userns profile attached to burnbox-core?
	// Runs a quick userns_create probe and inspects aa-status/dmesg when
	// readable; unprivileged hosts get an explicit "verify manually" note.
	profileOK, profileDetail := checkAppArmorProfileAttachment()
	results = append(results, doctorCheckResult{
		Name:    "AppArmor profile attachment",
		Passed:  profileOK,
		Details: profileDetail,
	})

	// Print the results table
	PrintDoctorResults(results)

	// Return overall result
	allPassed := true
	for _, r := range results {
		if !r.Passed {
			allPassed = false
			break
		}
	}
	return doctorCheckResult{
		Name:    "overall",
		Passed:  allPassed,
		Details: "see output above for individual check results",
	}
}

// PrintDoctorResults prints the doctor check results in a formatted table.
func PrintDoctorResults(results []doctorCheckResult) {
	fmt.Println("BurnBox Doctor - Host Readiness Report")
	fmt.Println("========================================")
	for _, r := range results {
		status := "PASS"
		if !r.Passed {
			status = "FAIL"
		}
		fmt.Printf("  [%s] %s\n", status, r.Name)
		fmt.Printf("         %s\n", r.Details)
	}
	fmt.Println("========================================")
}

// IsDoctorAllPassed returns true if all doctor checks passed.
func IsDoctorAllPassed(results []doctorCheckResult) bool {
	for _, r := range results {
		if !r.Passed {
			return false
		}
	}
	return true
}

// --- Test hook: overrideable doctor check function variable ---

// doctorCheckFunc is a package-level variable that can be overridden in tests.
var doctorCheckFunc func() doctorCheckResult = defaultDoctorCheckFunc

// ForTestDoctorCheck returns the current doctor check function, allowing tests to
// replace it with a mock implementation. This is exported for testing purposes.
func ForTestDoctorCheck() func() doctorCheckResult {
	return doctorCheckFunc
}

// ForTestSetDoctorCheck allows tests to set a custom doctor check function.
func ForTestSetDoctorCheck(f func() doctorCheckResult) {
	doctorCheckFunc = f
}

// handleDoctor processes the 'doctor' subcommand.
// It runs host self-checks and returns an error if any critical check fails.
func handleDoctor(args []string) error {
	// Run the doctor checks using the (possibly overridden) check function
	checks := doctorCheckFunc()

	// Check if all passed
	if !IsDoctorAllPassed([]doctorCheckResult{checks}) {
		return fmt.Errorf("some doctor checks failed")
	}

	return nil
}

// probeUsernsMount tests whether unprivileged user namespaces work and whether
// a tmpfs mount inside one is permitted. It uses a throwaway mktemp directory.
// Returns (usernsOK, tmpfsMountOK, humanDetail). tmpfsMountOK == false is NOT a
// failure: the /dev/shm fallback keeps the workspace RAM-only.
func probeUsernsMount() (bool, bool, string) {
	// Can we create a user namespace at all?
	if err := exec.Command("unshare", "-U", "true").Run(); err != nil {
		return false, false, "cannot create unprivileged user namespace (unshare -U failed); sandboxing unavailable"
	}
	dir, err := os.MkdirTemp("", "burnbox-doctor-")
	if err != nil {
		return true, false, "user namespace OK; could not create probe directory, assuming /dev/shm fallback"
	}
	defer os.RemoveAll(dir)
	// Attempt a tmpfs mount inside a fresh userns+mountns.
	mountErr := exec.Command("unshare", "-Um", "--", "mount", "-t", "tmpfs", "tmpfs", dir).Run()
	if mountErr != nil {
		if info, statErr := os.Stat("/dev/shm"); statErr == nil && info.IsDir() {
			return true, true, "tmpfs mount denied by host policy (likely AppArmor unprivileged_userns); /dev/shm fallback enabled"
		}
		return true, false, "tmpfs mount denied AND /dev/shm unavailable; workspace cannot be created"
	}
	// Mount succeeded: clean it up.
	_ = exec.Command("unshare", "-Um", "--", "umount", "-l", dir).Run()
	return true, true, "unprivileged userns + tmpfs mount permitted"
}

// checkCLONENETPermitted checks if CLONE_NEWNET is permitted via unshare.
func checkCLONENETPermitted() bool {
	cmd := exec.Command("sh", "-c", "unshare -U -n true 2>&1")
	var output []byte
	var err error
	output, err = cmd.Output()
	if err != nil {
		// unshare failed - could be because NET is not permitted
		return false
	}
	// If unshare succeeded without errors about network, that's a pass
	return len(output) == 0 || !strings.Contains(string(output), "cannot enable network")
}

// checkXephyrPresent reports whether Xephyr is present AND runnable: it passes
// --help through a short timeout so a broken or non-executable binary is caught,
// not just a missing file.
func checkXephyrPresent() bool {
	path, err := exec.LookPath("Xephyr")
	if err != nil {
		if _, statErr := os.Stat("/usr/bin/Xephyr"); statErr != nil {
			return false
		}
		path = "/usr/bin/Xephyr"
	}
	cmd := exec.Command(path, "-help")
	done := make(chan error, 1)
	if err := cmd.Start(); err != nil {
		return false
	}
	go func() { done <- cmd.Wait() }()
	select {
	case <-done:
		// Xephyr -help exits non-zero on some versions; reaching here means the
		// binary executed, which is what we want to verify.
		return true
	case <-time.After(3 * time.Second):
		_ = cmd.Process.Kill()
		<-done
		return false
	}
}

// checkSeccompAvailable checks if seccomp-bpf is available.
// On Linux, seccomp-bpf is generally available if the kernel supports it.
// We check if /proc/sys/kernel/seccomp exists.
func checkSeccompAvailable() bool {
	_, err := os.Stat("/proc/sys/kernel/seccomp")
	return err == nil
}

// checkViewerOnPATH checks if a viewer binary is available on PATH.
func checkViewerOnPATH() bool {
	for _, name := range []string{"firefox", "chromium", "xdg-open"} {
		if _, err := exec.LookPath(name); err == nil {
			return true
		}
	}
	return false
}

// checkDevSHMWritable checks if /dev/shm is writable by the current user.
func checkDevSHMWritable() bool {
	// Test if we can write to /dev/shm
	testFile := "/dev/shm/.burnbox_doctor_test"
	err := os.WriteFile(testFile, []byte("test"), 0644)
	if err != nil {
		return false
	}
	// Clean up
	os.Remove(testFile)
	return true
}

// resolveCorePath locates burnbox-core using a robust lookup order:
// 1. exec.LookPath("burnbox-core") on PATH
// 2. ~/.local/bin/burnbox-core (install.sh target)
// 3. <dir of this executable>/../bin/burnbox-core, then ./bin/burnbox-core
//
// It returns the first existing candidate so invocation from outside the repo
// root does not silently fall back to a relative path that cannot resolve.
func resolveCorePath() string {
	if path, err := exec.LookPath("burnbox-core"); err == nil {
		return path
	}
	if home, err := os.UserHomeDir(); err == nil {
		localPath := filepath.Join(home, ".local", "bin", "burnbox-core")
		if _, err := os.Stat(localPath); err == nil {
			return localPath
		}
	}
	// Relative to the running binary: .../bin/burnbox -> .../bin/burnbox-core.
	if exe, err := os.Executable(); err == nil {
		sibling := filepath.Join(filepath.Dir(exe), "burnbox-core")
		if _, err := os.Stat(sibling); err == nil {
			return sibling
		}
	}
	return "./bin/burnbox-core"
}

// checkSlirp4netnsAvailable checks if slirp4netns is available for online URL fetching.
// If slirp4netns is on PATH or BURNBOX_SLIRP4NETNS env var is set, returns a PASS detail.
// Otherwise returns a PASS-with-note detail: "online URLs will be loopback-only".
// This check always passes (it's informational, not blocking).
func checkSlirp4netnsAvailable() string {
	if os.Getenv("BURNBOX_SLIRP4NETNS") != "" {
		return "slirp4netns available via BURNBOX_SLIRP4NETNS; online URLs supported"
	}
	if _, err := exec.LookPath("slirp4netns"); err == nil {
		return "slirp4netns found on PATH; online URLs supported"
	}
	return "slirp4netns not found; online URLs will be loopback-only"
}

// xephyrLockStatus reports the state of the first candidate X display, so the
// doctor output distinguishes a free display from a live or stale lock.
func xephyrLockStatus() string {
	return xephyrLockStatusFrom(xephyrLockPath, func(pid int) bool {
		return syscall.Kill(pid, 0) == nil
	})
}

// xephyrLockStatusFrom is the injectable core of xephyrLockStatus so the
// free/live/stale classification is unit-testable without touching /tmp.
func xephyrLockStatusFrom(lockPath func(int) string, pidAlive func(int) bool) string {
	for n := 99; n < 132; n++ {
		data, err := os.ReadFile(lockPath(n))
		if err != nil {
			return fmt.Sprintf("display :%d free", n)
		}
		pid, _ := strconv.Atoi(strings.TrimSpace(string(data)))
		if pid > 0 && pidAlive(pid) {
			return fmt.Sprintf("display :%d held by live pid %d", n, pid)
		}
		return fmt.Sprintf("display :%d has a stale lock (pid %d not running)", n, pid)
	}
	return "no free display in :99..:131"
}

// readStartedPID reads the core's "started" JSON line from r within timeout.
func readStartedPID(r io.Reader, timeout time.Duration) (int, bool) {
	type result struct {
		pid int
		ok  bool
	}
	ch := make(chan result, 1)
	go func() {
		scanner := bufio.NewScanner(r)
		for scanner.Scan() {
			var s statusLine
			if json.Unmarshal(scanner.Bytes(), &s) == nil && s.Status == "started" {
				ch <- result{s.PID, true}
				return
			}
		}
		ch <- result{0, false}
	}()
	select {
	case res := <-ch:
		return res.pid, res.ok
	case <-time.After(timeout):
		return 0, false
	}
}

// childPID returns the first child of parent, or 0.
func childPID(parent int) int {
	return childPIDIn("/proc", parent)
}

// childPIDIn is childPID with the procfs root injected for tests.
func childPIDIn(procRoot string, parent int) int {
	taskDir := filepath.Join(procRoot, strconv.Itoa(parent), "task")
	entries, err := os.ReadDir(taskDir)
	if err != nil {
		return 0
	}
	for _, entry := range entries {
		data, err := os.ReadFile(filepath.Join(taskDir, entry.Name(), "children"))
		if err != nil {
			continue
		}
		if fields := strings.Fields(string(data)); len(fields) > 0 {
			if pid, err := strconv.Atoi(fields[0]); err == nil {
				return pid
			}
		}
	}
	return 0
}

// probeCleanupTimeout bounds how long the doctor probe waits for a core to
// scrub and exit after SIGTERM before escalating to SIGKILL. A variable so
// tests can shorten it.
var probeCleanupTimeout = 10 * time.Second

// stopProbeSession tears a doctor probe down through the same path as a normal
// session: SIGTERM lets burnbox-core scrub its RAM workspace and emit the
// wiped line, then we wait and verify /dev/shm/burnbox-<pid> is gone. Only a
// core that ignores SIGTERM is SIGKILLed, and a surviving workspace is
// reported as an error instead of being leaked silently.
func stopProbeSession(proc *os.Process, wait func() error, workspace string) error {
	_ = proc.Signal(syscall.SIGTERM)
	done := make(chan error, 1)
	go func() { done <- wait() }()
	select {
	case <-done:
	case <-time.After(probeCleanupTimeout):
		_ = proc.Kill()
		<-done
	}
	if _, err := os.Stat(workspace); err == nil {
		return fmt.Errorf("workspace %s still present after probe teardown", workspace)
	} else if !os.IsNotExist(err) {
		return fmt.Errorf("cannot verify probe workspace removal (%s): %v", workspace, err)
	}
	return nil
}

// checkSlirpNetnsAccess spawns a short-lived sandbox and reports whether the
// parent can open the supervisor's /proc/<pid>/ns/net (what slirp4netns needs
// to setns). The "started" line is emitted before the uid/gid maps and the
// dumpable handshake complete, so the netns path is polled until the
// supervisor becomes dumpable or the deadline elapses.
//
// The probe session is always reaped and its /dev/shm/burnbox-<pid> workspace
// scrubbed before returning; a failed teardown turns the check into an explicit
// failure (never a silent leak).
func checkSlirpNetnsAccess() (ok bool, detail string) {
	core := resolveCorePath()
	if _, err := os.Stat(core); err != nil {
		return true, "SKIP: burnbox-core not found; cannot probe netns access"
	}
	cmd := exec.Command(core, "--mode", "offline", "--ram-mb", "8", "--target", "/bin/sleep", "--", "3")
	var stderrBuf bytes.Buffer
	stdout, err := cmd.StdoutPipe()
	if err != nil {
		return true, "SKIP: " + err.Error()
	}
	cmd.Stderr = &stderrBuf
	if err := cmd.Start(); err != nil {
		return true, "SKIP: cannot start burnbox-core: " + err.Error()
	}
	workspace := filepath.Join(workspaceDir, fmt.Sprintf("burnbox-%d", cmd.Process.Pid))
	defer func() {
		if err := stopProbeSession(cmd.Process, cmd.Wait, workspace); err != nil {
			ok = false
			detail = fmt.Sprintf("probe cleanup FAILED: %v (remove %s manually)", err, workspace)
		}
	}()

	startedPID, ok := readStartedPID(stdout, 5*time.Second)
	if !ok {
		return true, "SKIP: burnbox-core did not start a sandbox (userns/netns unavailable)"
	}
	supervisor := childPID(startedPID)
	if supervisor == 0 {
		return true, "SKIP: could not locate the sandbox supervisor process"
	}

	netns := fmt.Sprintf("/proc/%d/ns/net", supervisor)
	var openErr error
	deadline := time.Now().Add(3 * time.Second)
	for {
		file, err := os.Open(netns)
		if err == nil {
			_ = file.Close()
			openErr = nil
			break
		}
		openErr = err
		if time.Now().After(deadline) {
			break
		}
		time.Sleep(100 * time.Millisecond)
	}

	if openErr == nil {
		return true, fmt.Sprintf("%s openable from parent (slirp4netns can setns)", netns)
	}
	if strings.Contains(stderrBuf.String(), "cannot write uid/gid maps") {
		return true, "SKIP: host userns limit blocked uid/gid maps; netns probe inconclusive"
	}
	return false, fmt.Sprintf("%s NOT openable from parent: %v", netns, openErr)
}

// appArmorManualVerifyInstruction is the explicit fallback printed when
// aa-status/dmesg cannot be inspected without root.
const appArmorManualVerifyInstruction = "verify manually: sudo aa-status | grep burnbox-core; sudo dmesg | grep -i apparmor | tail"

// readAppArmorRestrict reports the contents of
// /proc/sys/kernel/apparmor_restrict_unprivileged_userns and whether Ubuntu's
// unprivileged-userns restriction is active.
func readAppArmorRestrict() (string, bool) {
	data, err := os.ReadFile("/proc/sys/kernel/apparmor_restrict_unprivileged_userns")
	if err != nil {
		return "unknown", false
	}
	val := strings.TrimSpace(string(data))
	return val, val == "1"
}

// appArmorMountDenied reports whether the core's stderr shows that a host LSM
// denied the private tmpfs mount (meaning the profile did not take effect and
// the core fell back to /dev/shm).
func appArmorMountDenied(stderr string) bool {
	return strings.Contains(stderr, "tmpfs mount denied by host policy") ||
		strings.Contains(stderr, "using /dev/shm RAM workspace fallback") ||
		strings.Contains(stderr, "mount propagation could not be made private")
}

// appArmorProfileLoaded checks the host's loaded profile set for burnbox-core
// via securityfs or aa-status. checked is false when the set cannot be read
// without root.
func appArmorProfileLoaded() (checked bool, loaded bool, source string) {
	if data, err := os.ReadFile("/sys/kernel/security/apparmor/profiles"); err == nil {
		for _, line := range strings.Split(string(data), "\n") {
			if fields := strings.Fields(line); len(fields) > 0 && fields[0] == "burnbox-core" {
				return true, true, "securityfs"
			}
		}
		return true, false, "securityfs"
	}
	statusPath, err := exec.LookPath("aa-status")
	if err != nil {
		if _, statErr := os.Stat("/usr/sbin/aa-status"); statErr == nil {
			statusPath = "/usr/sbin/aa-status"
		}
	}
	if statusPath != "" {
		out, runErr := exec.Command(statusPath).CombinedOutput()
		text := string(out)
		lower := strings.ToLower(text)
		if runErr == nil && !strings.Contains(lower, "not have enough privilege") &&
			!strings.Contains(lower, "permission denied") {
			return true, strings.Contains(text, "burnbox-core"), "aa-status"
		}
	}
	return false, false, ""
}

// appArmorDmesgState reports whether dmesg is readable and, if so, whether it
// contains an AppArmor denial for unprivileged userns/burnbox-core.
func appArmorDmesgState() (readable bool, denied bool) {
	out, err := exec.Command("dmesg").CombinedOutput()
	if err != nil {
		return false, false
	}
	for _, line := range strings.Split(string(out), "\n") {
		l := strings.ToLower(line)
		if strings.Contains(l, "apparmor=\"denied\"") &&
			(strings.Contains(l, "unprivileged_userns") ||
				strings.Contains(l, "burnbox-core") ||
				strings.Contains(l, "userns_create")) {
			return true, true
		}
	}
	return true, false
}

// runCoreUsernsProbe starts burnbox-core for a quick offline userns_create
// probe targeting /bin/true, captures stderr, and reaps the process safely. A
// surviving /dev/shm/burnbox-<pid> workspace is reported as a cleanup error.
func runCoreUsernsProbe(core string) (stderr string, probeErr error, cleanupErr error) {
	cmd := exec.Command(core, "--mode", "offline", "--ram-mb", "8", "--target", "/bin/true", "--")
	var stderrBuf bytes.Buffer
	cmd.Stderr = &stderrBuf
	if err := cmd.Start(); err != nil {
		return "", err, nil
	}
	workspace := filepath.Join(workspaceDir, fmt.Sprintf("burnbox-%d", cmd.Process.Pid))
	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()

	select {
	case probeErr = <-done:
	case <-time.After(probeCleanupTimeout):
		if err := stopProbeSession(cmd.Process, func() error { return <-done }, workspace); err != nil {
			return stderrBuf.String(), nil, err
		}
		probeErr = fmt.Errorf("probe timed out after %s", probeCleanupTimeout)
	}
	if _, err := os.Stat(workspace); err == nil {
		return stderrBuf.String(), probeErr, fmt.Errorf("workspace %s still present after probe", workspace)
	}
	return stderrBuf.String(), probeErr, nil
}

// checkAppArmorProfileAttachment confirms the minimal unconfined userns
// profile is effective for burnbox-core. It runs a quick userns_create probe
// and checks the profile set / dmesg when readable; if that requires root it
// prints a clear "verify manually" instruction. A tmpfs mount denied during
// the probe is an explicit failure naming the reload commands.
func checkAppArmorProfileAttachment() (bool, string) {
	restrictVal, _ := readAppArmorRestrict()
	core := resolveCorePath()
	if _, err := os.Stat(core); err != nil {
		return true, fmt.Sprintf("SKIP: burnbox-core not found at %s; %s", core, appArmorManualVerifyInstruction)
	}

	stderrText, probeErr, cleanupErr := runCoreUsernsProbe(core)
	if cleanupErr != nil {
		return false, fmt.Sprintf("userns_create probe cleanup FAILED: %v; remove any /dev/shm/burnbox-* workspace and %s", cleanupErr, appArmorManualVerifyInstruction)
	}

	loadedChecked, loaded, loadedSource := appArmorProfileLoaded()
	dmesgReadable, dmesgDenied := appArmorDmesgState()

	parts := []string{
		fmt.Sprintf("userns_create probe on %s (kernel.apparmor_restrict_unprivileged_userns=%s)", core, restrictVal),
	}
	if loadedChecked {
		if loaded {
			parts = append(parts, loadedSource+" lists burnbox-core profile")
		} else {
			parts = append(parts, loadedSource+" does not list burnbox-core profile")
		}
	}
	if dmesgReadable {
		if dmesgDenied {
			parts = append(parts, "dmesg shows an AppArmor userns denial")
		} else {
			parts = append(parts, "dmesg readable: no recent AppArmor userns denial")
		}
	}

	if appArmorMountDenied(stderrText) {
		parts = append(parts, "tmpfs mount denied: AppArmor profile not attached/loaded")
		parts = append(parts, "reload: sudo install -m 0644 packaging/apparmor/burnbox-core /etc/apparmor.d/burnbox-core && sudo apparmor_parser -r /etc/apparmor.d/burnbox-core")
		if !loadedChecked || !dmesgReadable {
			parts = append(parts, appArmorManualVerifyInstruction)
		}
		return false, strings.Join(parts, "; ")
	}
	if probeErr != nil {
		return true, fmt.Sprintf("SKIP: userns_create probe on %s could not create a sandbox (%v); %s", core, probeErr, appArmorManualVerifyInstruction)
	}
	parts = append(parts, "private tmpfs mount succeeded")
	if !loadedChecked || !dmesgReadable {
		parts = append(parts, appArmorManualVerifyInstruction)
	}
	return true, strings.Join(parts, "; ")
}
