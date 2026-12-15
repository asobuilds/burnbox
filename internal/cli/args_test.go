package cli

import (
	"os"
	"path/filepath"
	"strings"
	"testing"
)

func stubViewer(path string) func() string {
	return func() string { return path }
}

func TestBuildCoreArgsMultipleCopyIn(t *testing.T) {
	args, err := buildCoreArgs(
		"/host/a.pdf", "offline", 256,
		[]string{"/host/a.pdf", "/host/b.pdf"}, "",
		stubViewer("/usr/bin/xdg-open"),
	)
	if err != nil {
		t.Fatalf("buildCoreArgs: %v", err)
	}
	// Every --copy-in must be followed by exactly one path (ArgAction::Append).
	// The duplicated target basename must not be staged twice.
	var staged []string
	for i, arg := range args {
		if arg == "--copy-in" {
			if i+1 >= len(args) {
				t.Fatalf("--copy-in without value: %v", args)
			}
			staged = append(staged, args[i+1])
		}
	}
	want := []string{"/host/a.pdf", "/host/b.pdf"}
	if strings.Join(staged, ",") != strings.Join(want, ",") {
		t.Fatalf("staged = %v, want %v (args %v)", staged, want, args)
	}
}

func TestBuildCoreArgsAutoStagesTarget(t *testing.T) {
	args, err := buildCoreArgs(
		"/host/report.pdf", "offline", 128, nil, "",
		stubViewer("/usr/bin/xdg-open"),
	)
	if err != nil {
		t.Fatalf("buildCoreArgs: %v", err)
	}
	joined := strings.Join(args, " ")
	if !strings.Contains(joined, "--copy-in /host/report.pdf") {
		t.Fatalf("target not auto-staged: %v", args)
	}
	// Local files now use the resolved viewer, not a hardcoded xdg-open.
	if !strings.Contains(joined, "--target /usr/bin/xdg-open") {
		t.Fatalf("viewer not resolved through findViewer: %v", args)
	}
}

func TestBuildCoreArgsURLNeverRawTarget(t *testing.T) {
	args, err := buildCoreArgs(
		"https://example.com", "online", 512, nil, "",
		stubViewer("/opt/firefox/firefox"),
	)
	if err != nil {
		t.Fatalf("buildCoreArgs: %v", err)
	}
	for i, arg := range args {
		if arg == "--target" && args[i+1] == "https://example.com" {
			t.Fatalf("raw URL passed as --target: %v", args)
		}
	}
	joined := strings.Join(args, " ")
	if !strings.Contains(joined, "--target /opt/firefox/firefox -- --no-remote https://example.com") {
		t.Fatalf("unexpected URL arg shape: %v", args)
	}
}

func TestBuildCoreArgsNoViewer(t *testing.T) {
	if _, err := buildCoreArgs("/host/a.pdf", "offline", 64, nil, "", stubViewer("")); err == nil {
		t.Fatal("expected an error when no viewer is available")
	}
}

func TestBuildCoreArgsScreenshotAbsolutePath(t *testing.T) {
	args, err := buildCoreArgs(
		"/host/report.html", "online", 256, nil, "/tmp/bb_acc_shot.png",
		stubViewer("/snap/firefox/current/usr/lib/firefox/firefox"),
	)
	if err != nil {
		t.Fatalf("buildCoreArgs: %v", err)
	}
	joined := strings.Join(args, " ")
	if !strings.Contains(joined, "--screenshot /tmp/bb_acc_shot.png") {
		t.Fatalf("expected absolute screenshot path in args: %v", args)
	}
	if !strings.Contains(joined, "--headless") {
		t.Fatalf("expected headless for firefox screenshot: %v", args)
	}
}

func TestReplaceEnvDeduplicates(t *testing.T) {
	env := []string{"PATH=/bin", "DISPLAY=:0", "HOME=/root", "DISPLAY=:1"}
	got := replaceEnv(env, "DISPLAY", ":99")
	count := 0
	for _, e := range got {
		if strings.HasPrefix(e, "DISPLAY=") {
			count++
			if e != "DISPLAY=:99" {
				t.Fatalf("unexpected DISPLAY entry %q", e)
			}
		}
	}
	if count != 1 {
		t.Fatalf("DISPLAY appears %d times, want exactly 1: %v", count, got)
	}
	// Other variables preserved.
	if !contains(got, "PATH=/bin") || !contains(got, "HOME=/root") {
		t.Fatalf("unrelated env lost: %v", got)
	}
}

func contains(env []string, want string) bool {
	for _, e := range env {
		if e == want {
			return true
		}
	}
	return false
}

func TestIsNativeELFReadsHeaderOnly(t *testing.T) {
	dir := t.TempDir()
	elf := filepath.Join(dir, "elf")
	// ELF magic followed by a large payload: only the header matters.
	payload := append([]byte{0x7f, 'E', 'L', 'F'}, make([]byte, 1<<20)...)
	if err := os.WriteFile(elf, payload, 0o755); err != nil {
		t.Fatal(err)
	}
	if !isNativeELF(elf) {
		t.Fatal("real ELF not recognized")
	}
	shim := filepath.Join(dir, "shim")
	if err := os.WriteFile(shim, []byte("#!/bin/sh\nexec snap-confine run\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	if isNativeELF(shim) {
		t.Fatal("snap shim must be rejected")
	}
	if isNativeELF(filepath.Join(dir, "missing")) {
		t.Fatal("missing file must be rejected")
	}
}

func TestExitErrorCarriesCode(t *testing.T) {
	var err error = exitError{code: 3, msg: "seccomp"}
	coded, ok := err.(interface{ ExitCode() int })
	if !ok || coded.ExitCode() != 3 {
		t.Fatalf("exitError must expose ExitCode()==3, got %v", err)
	}
}

func TestViewerArgsScreenshotOrdering(t *testing.T) {
	// Firefox: --headless --window-size=<size> --screenshot <path> <url> (screenshot before URL).
	ff := strings.Join(viewerArgs("/usr/lib/firefox/firefox", "https://e.com", "/tmp/s.png"), " ")
	if !strings.Contains(ff, "--headless --window-size=1280,800 --screenshot /tmp/s.png https://e.com") {
		t.Fatalf("firefox screenshot ordering wrong: %s", ff)
	}

	// Chromium: x11 + no-sandbox, --headless=new --screenshot=<path> <url>.
	ch := strings.Join(viewerArgs("/usr/bin/chromium", "https://e.com", "/tmp/s.png"), " ")
	for _, want := range []string{
		"--ozone-platform=x11", "--no-sandbox",
		"--headless=new --screenshot=/tmp/s.png https://e.com",
	} {
		if !strings.Contains(ch, want) {
			t.Fatalf("chrome args %q missing %q", ch, want)
		}
	}

	// xdg-open must never receive --screenshot.
	xdg := strings.Join(viewerArgs("/usr/bin/xdg-open", "report.pdf", "/tmp/s.png"), " ")
	if strings.Contains(xdg, "--screenshot") {
		t.Fatalf("xdg-open got --screenshot: %s", xdg)
	}
}

func TestSanitizeCoreEnv(t *testing.T) {
	env := []string{
		"DISPLAY=:0",
		"WAYLAND_DISPLAY=wayland-0",
		"XDG_SESSION_TYPE=wayland",
		"GDK_BACKEND=wayland",
		"http_proxy=http://127.0.0.1:1",
		"HTTPS_PROXY=http://127.0.0.1:1",
		"XAUTHORITY=/run/user/1000/gdm/Xauthority",
		"PATH=/usr/bin",
	}
	got := sanitizeCoreEnv(env, ":99")
	joined := strings.Join(got, "\n")
	for _, banned := range []string{
		"DISPLAY=:0", "WAYLAND_DISPLAY", "XDG_SESSION_TYPE=wayland",
		"GDK_BACKEND=wayland", "http_proxy", "HTTPS_PROXY", "XAUTHORITY",
	} {
		if strings.Contains(joined, banned) {
			t.Errorf("sanitizeCoreEnv kept %q:\n%s", banned, joined)
		}
	}
	for _, want := range []string{
		"DISPLAY=:99", "XDG_SESSION_TYPE=x11", "GDK_BACKEND=x11",
		"QT_QPA_PLATFORM=xcb", "PATH=/usr/bin",
	} {
		if !strings.Contains(joined, want) {
			t.Errorf("sanitizeCoreEnv missing %q:\n%s", want, joined)
		}
	}
	if strings.Count(joined, "DISPLAY=") != 1 {
		t.Errorf("DISPLAY must appear exactly once:\n%s", joined)
	}
}

func TestSanitizeCoreEnvPreserveProxy(t *testing.T) {
	env := []string{"BURNBOX_PRESERVE_PROXY=1", "http_proxy=http://10.0.0.1:3128"}
	joined := strings.Join(sanitizeCoreEnv(env, ":99"), "\n")
	if !strings.Contains(joined, "http_proxy=http://10.0.0.1:3128") {
		t.Fatalf("proxy not preserved on request:\n%s", joined)
	}
}
