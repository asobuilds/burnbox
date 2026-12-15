//go:build linux

package cli

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"
)

// buildBurnbox compiles the real burnbox binary once for signal tests. It
// SKIPs honestly when no Go toolchain/network-free build is possible.
func buildBurnbox(t *testing.T) string {
	t.Helper()
	bin := filepath.Join(t.TempDir(), "burnbox")
	cmd := exec.Command("go", "build", "-o", bin, "burnbox/cmd/burnbox")
	cmd.Dir = repoRoot(t)
	if out, err := cmd.CombinedOutput(); err != nil {
		t.Skipf("SKIP: cannot build burnbox: %v\n%s", err, out)
	}
	return bin
}

func repoRoot(t *testing.T) string {
	t.Helper()
	wd, err := os.Getwd()
	if err != nil {
		t.Fatal(err)
	}
	return filepath.Join(wd, "..", "..")
}

// signalCore installs a fake burnbox-core that traps SIGTERM, prints a marker,
// and exits 1 (the interrupted-session code). The orchestrator must forward
// the signal, wait for that cleanup, and then exit 143.
func signalCore(t *testing.T) {
	t.Helper()
	dir := t.TempDir()
	script := `#!/bin/sh
echo '{"status": "started", "pid": 1, "mount_point": "/tmp/burnbox-1"}'
sleep 30 &
child=$!
trap 'kill $child 2>/dev/null; echo CORE_GOT_SIGTERM >&2; echo "{\"status\": \"wiped\", \"pid\": 1, \"mount_point\": \"/tmp/burnbox-1\"}"; exit 1' TERM
wait
`
	if err := os.WriteFile(filepath.Join(dir, "burnbox-core"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("BURNBOX_VIEWER", "/usr/bin/xdg-open")
}

// TestBurnboxForwardsSIGTERMAndExits143: the orchestrator relays SIGTERM to the
// running core, waits for its cleanup, and exits 143 (not 0).
func TestBurnboxForwardsSIGTERMAndExits143(t *testing.T) {
	burnbox := buildBurnbox(t)
	signalCore(t)

	cmd := exec.Command(burnbox, "open", "https://example.com")
	var stderr strings.Builder
	cmd.Stderr = &stderr
	cmd.Stdout = nil
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	// Give the orchestrator time to start the core and reach its wait loop.
	time.Sleep(1500 * time.Millisecond)
	if err := cmd.Process.Signal(syscall.SIGTERM); err != nil {
		t.Fatal(err)
	}

	done := make(chan error, 1)
	go func() { done <- cmd.Wait() }()
	select {
	case <-done:
	case <-time.After(15 * time.Second):
		_ = cmd.Process.Kill()
		t.Fatal("burnbox did not exit after SIGTERM")
	}

	if !strings.Contains(stderr.String(), "CORE_GOT_SIGTERM") {
		t.Fatalf("core never received the forwarded SIGTERM; stderr: %s", stderr.String())
	}
	if code := cmd.ProcessState.ExitCode(); code != 143 {
		t.Fatalf("burnbox exit = %d, want 143 after SIGTERM; stderr: %s", code, stderr.String())
	}
}
