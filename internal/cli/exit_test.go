package cli

import (
	"errors"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// fakeCore writes a shell script named burnbox-core into dir and puts dir on
// PATH so resolveCorePath finds it. The script exits with the given code after
// emitting the started line (as the real core does before a failure).
func fakeCore(t *testing.T, code int) {
	t.Helper()
	dir := t.TempDir()
	script := "#!/bin/sh\n" +
		"echo '{\"status\": \"started\", \"pid\": 1, \"mount_point\": \"/tmp/burnbox-1\"}'\n" +
		"exit " + itoa(code) + "\n"
	if err := os.WriteFile(filepath.Join(dir, "burnbox-core"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("BURNBOX_VIEWER", "/usr/bin/xdg-open")
	restore := replaceSetupXephyr(func() (string, *exec.Cmd) { return ":0", nil })
	t.Cleanup(restore)
}

func itoa(n int) string {
	if n == 0 {
		return "0"
	}
	var digits []byte
	for n > 0 {
		digits = append([]byte{byte('0' + n%10)}, digits...)
		n /= 10
	}
	return string(digits)
}

// TestHandleOpenPropagatesExitCodes: the core's exit status is mapped onto the
// AGREEMENT contract (0 clean, 2 namespace, 3 seccomp, everything else 1).
func TestHandleOpenPropagatesExitCodes(t *testing.T) {
	cases := []struct {
		core int
		want int
	}{
		{0, 0},
		{1, 1},
		{2, 2},
		{3, 3},
		{42, 1},
	}
	for _, tc := range cases {
		t.Run("core_"+itoa(tc.core), func(t *testing.T) {
			fakeCore(t, tc.core)
			err := handleOpen([]string{"https://example.com"})
			if tc.want == 0 {
				if err != nil {
					t.Fatalf("clean core exit must be success, got %v", err)
				}
				return
			}
			var coded interface{ ExitCode() int }
			if !errors.As(err, &coded) {
				t.Fatalf("expected a coded error, got %v", err)
			}
			if coded.ExitCode() != tc.want {
				t.Fatalf("core exit %d mapped to %d, want %d", tc.core, coded.ExitCode(), tc.want)
			}
		})
	}
}

// TestStartedLineThenFailureIsNotSwallowed: a started line followed by a
// non-zero exit still returns an error (never reports success).
func TestStartedLineThenFailureIsNotSwallowed(t *testing.T) {
	fakeCore(t, 2)
	err := handleOpen([]string{"https://example.com"})
	if err == nil {
		t.Fatal("started JSON followed by failure must still return non-zero")
	}
	if !strings.Contains(err.Error(), "status 2") {
		t.Fatalf("unexpected error: %v", err)
	}
}

// TestViewerStderrCapturedOnFailure: the in-sandbox viewer's stderr (routed
// through the core's stderr) is captured and printed when the core fails, so
// the cause (seccomp kill, missing display, ...) is visible.
func TestViewerStderrCapturedOnFailure(t *testing.T) {
	dir := t.TempDir()
	script := `#!/bin/sh
echo '{"status": "started", "pid": 1, "mount_point": "/tmp/burnbox-1"}'
echo 'VIEWER_DIAG: unable to open display' >&2
exit 1
`
	if err := os.WriteFile(filepath.Join(dir, "burnbox-core"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("BURNBOX_VIEWER", "/usr/bin/xdg-open")
	restore := replaceSetupXephyr(func() (string, *exec.Cmd) { return ":0", nil })
	defer restore()

	stderr := captureStderr(t, func() {
		if err := handleOpen([]string{"https://example.com"}); err == nil {
			t.Fatal("expected failure")
		}
	})
	if !strings.Contains(stderr, "--- viewer/core stderr (exit 1) ---") {
		t.Fatalf("viewer stderr header missing: %q", stderr)
	}
	if !strings.Contains(stderr, "VIEWER_DIAG: unable to open display") {
		t.Fatalf("viewer stderr not printed: %q", stderr)
	}
}
