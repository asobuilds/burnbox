package cli

import (
	"bytes"
	"io"
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"
)

// TestFindViewerHonorsNativeELFOverride: BURNBOX_VIEWER pointing at a native
// ELF is returned verbatim, with no warning.
func TestFindViewerHonorsNativeELFOverride(t *testing.T) {
	dir := t.TempDir()
	elf := filepath.Join(dir, "my-viewer")
	if err := os.WriteFile(elf, []byte{0x7f, 'E', 'L', 'F', 0x02, 0x01}, 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("BURNBOX_VIEWER", elf)
	if got := findViewer(); got != elf {
		t.Fatalf("findViewer() = %q, want %q", got, elf)
	}
}

// TestFindViewerWarnsOnNonELFOverride: an explicit override that is a shell
// wrapper is still honored (user's choice) but must warn clearly on stderr.
func TestFindViewerWarnsOnNonELFOverride(t *testing.T) {
	dir := t.TempDir()
	wrapper := filepath.Join(dir, "firefox-wrapper")
	if err := os.WriteFile(wrapper, []byte("#!/bin/sh\nexec firefox \"$@\"\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("BURNBOX_VIEWER", wrapper)

	stderr := captureStderr(t, func() {
		if got := findViewer(); got != wrapper {
			t.Errorf("findViewer() = %q, want the honored override %q", got, wrapper)
		}
	})
	if !strings.Contains(stderr, "BURNBOX_VIEWER") || !strings.Contains(stderr, "not a native ELF") {
		t.Fatalf("expected a clear non-ELF warning, got stderr: %q", stderr)
	}
}

// replaceSetupXephyr swaps the Xephyr setup hook for the duration of a test.
func replaceSetupXephyr(fn func() (string, *exec.Cmd)) func() {
	old := setupXephyr
	setupXephyr = fn
	return func() { setupXephyr = old }
}

// captureStderr redirects os.Stderr for the duration of fn and returns what
// was written.
func captureStderr(t *testing.T, fn func()) string {
	t.Helper()
	reader, writer, err := os.Pipe()
	if err != nil {
		t.Fatal(err)
	}
	orig := os.Stderr
	os.Stderr = writer
	done := make(chan string, 1)
	go func() {
		var b strings.Builder
		buf := make([]byte, 4096)
		for {
			n, err := reader.Read(buf)
			b.Write(buf[:n])
			if err != nil {
				break
			}
		}
		done <- b.String()
	}()
	defer func() {
		os.Stderr = orig
		_ = writer.Close()
	}()
	fn()
	_ = writer.Close()
	return <-done
}

// TestViewerArgsURLWithoutScreenshot: normal URL browsing passes no screenshot
// flags, but Firefox still gets --no-remote and Chrome its x11 switches.
func TestViewerArgsURLWithoutScreenshot(t *testing.T) {
	ff := viewerArgs("/usr/lib/firefox/firefox", "https://example.com", "")
	if strings.Join(ff, " ") != "--no-remote https://example.com" {
		t.Fatalf("firefox URL args = %v", ff)
	}
	ch := strings.Join(viewerArgs("/usr/bin/chromium", "https://example.com", ""), " ")
	if ch != "--ozone-platform=x11 --no-sandbox https://example.com" {
		t.Fatalf("chrome URL args = %q", ch)
	}
}

// TestClassifyViewerKinds: basename classification drives the arg shape.
func TestClassifyViewerKinds(t *testing.T) {
	cases := map[string]viewerKind{
		"/usr/lib/firefox/firefox":     viewerFirefox,
		"/opt/firefox-esr/firefox-esr": viewerFirefox,
		"/usr/bin/chromium":            viewerChrome,
		"/usr/bin/chromium-browser":    viewerChrome,
		"/usr/bin/google-chrome":       viewerChrome,
		"/usr/bin/xdg-open":            viewerOther,
	}
	for path, want := range cases {
		if got := classifyViewer(path); got != want {
			t.Errorf("classifyViewer(%q) = %v, want %v", path, got, want)
		}
	}
}

// TestBuildCoreArgsModeTranslation: --offline/--online are translated by
// handleOpen into the core's --mode value; the pure builder passes it through.
func TestBuildCoreArgsModeTranslation(t *testing.T) {
	for _, mode := range []string{"offline", "online"} {
		args, err := buildCoreArgs("/host/a.pdf", mode, 64, nil, "", stubViewer("/usr/bin/xdg-open"))
		if err != nil {
			t.Fatal(err)
		}
		joined := strings.Join(args, " ")
		if !strings.Contains(joined, "--mode "+mode+" ") {
			t.Fatalf("mode %q not translated into args: %v", mode, args)
		}
	}
}

// TestBuildCoreArgsRamValue: the integer MB value is emitted as --ram-mb.
func TestBuildCoreArgsRamValue(t *testing.T) {
	args, err := buildCoreArgs("/host/a.pdf", "offline", 321, nil, "", stubViewer("/usr/bin/xdg-open"))
	if err != nil {
		t.Fatal(err)
	}
	joined := strings.Join(args, " ")
	if !strings.Contains(joined, "--ram-mb 321") {
		t.Fatalf("ram value missing: %v", args)
	}
}

// TestBuildCoreArgsChromeScreenshotOrdering: chrome screenshot flag precedes
// the target URL and keeps the x11/no-sandbox switches.
func TestBuildCoreArgsChromeScreenshotOrdering(t *testing.T) {
	args, err := buildCoreArgs(
		"https://example.com", "online", 128, nil, "/tmp/shot.png",
		stubViewer("/usr/bin/chromium"),
	)
	if err != nil {
		t.Fatal(err)
	}
	joined := strings.Join(args, " ")
	want := "--target /usr/bin/chromium -- --ozone-platform=x11 --no-sandbox --headless=new --screenshot=/tmp/shot.png https://example.com"
	if !strings.Contains(joined, want) {
		t.Fatalf("chrome screenshot args = %v\nwant substring %q", args, want)
	}
}

// TestHandleOpenScreenshotPathNormalization exercises the real handleOpen
// screenshot branch: a relative path is resolved, the parent dir created, the
// resolved path echoed for debugging, and a PNG artifact is accepted.
func TestHandleOpenScreenshotPathNormalization(t *testing.T) {
	dir, err := os.MkdirTemp("/var/tmp", "burnbox-shot-")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(dir)
	fakeCore := filepath.Join(dir, "burnbox-core")
	// Fake core: print the two JSON lines, then write a PNG to the --screenshot
	// path it was handed (proving handleOpen passed it through).
	script := `#!/bin/sh
shot=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--screenshot" ]; then shot="$a"; fi
  prev="$a"
done
echo '{"status": "started", "pid": 1, "mount_point": "/tmp/burnbox-1"}'
if [ -n "$shot" ]; then printf '\211PNG\r\n\032\n' > "$shot"; fi
echo '{"status": "wiped", "pid": 1, "mount_point": "/tmp/burnbox-1"}'
`
	if err := os.WriteFile(fakeCore, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}

	// resolveCorePath consults PATH first; put the fake core there. A
	// firefox-named viewer ensures the screenshot flag is passed through.
	fakeViewer := filepath.Join(dir, "firefox")
	if err := os.WriteFile(fakeViewer, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("BURNBOX_VIEWER", fakeViewer)
	restore := replaceSetupXephyr(func() (string, *exec.Cmd) { return ":0", nil })
	defer restore()

	// A relative screenshot path under the temp dir (chdir first).
	wd, _ := os.Getwd()
	if err := os.Chdir(dir); err != nil {
		t.Fatal(err)
	}
	defer os.Chdir(wd)

	stderr := captureStderr(t, func() {
		if err := handleOpen([]string{"https://example.com", "--screenshot", "shots/shot.png"}); err != nil {
			t.Fatalf("handleOpen: %v", err)
		}
	})
	if !strings.Contains(stderr, "screenshot path: "+filepath.Join(dir, "shots", "shot.png")) {
		t.Fatalf("resolved screenshot path not logged: %q", stderr)
	}
	if !strings.Contains(stderr, "screenshot artifact ok") {
		t.Fatalf("artifact not validated: %q", stderr)
	}
	if fi, err := os.Stat(filepath.Join(dir, "shots", "shot.png")); err != nil || fi.Size() == 0 {
		t.Fatalf("screenshot artifact missing: %v", err)
	}
}

// TestHandleOpenScreenshotRejectsNonPNG: a screenshot file without the PNG
// signature is a failure even when non-empty.
func TestHandleOpenScreenshotRejectsNonPNG(t *testing.T) {
	dir, err := os.MkdirTemp("/var/tmp", "burnbox-shot-")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(dir)
	fakeCore := filepath.Join(dir, "burnbox-core")
	script := `#!/bin/sh
shot=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--screenshot" ]; then shot="$a"; fi
  prev="$a"
done
echo '{"status": "started", "pid": 1, "mount_point": "/tmp/burnbox-1"}'
if [ -n "$shot" ]; then printf 'not-a-png' > "$shot"; fi
echo '{"status": "wiped", "pid": 1, "mount_point": "/tmp/burnbox-1"}'
`
	if err := os.WriteFile(fakeCore, []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	fakeViewer := filepath.Join(dir, "firefox")
	if err := os.WriteFile(fakeViewer, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("BURNBOX_VIEWER", fakeViewer)
	restore := replaceSetupXephyr(func() (string, *exec.Cmd) { return ":0", nil })
	defer restore()

	err = handleOpen([]string{"https://example.com", "--screenshot", filepath.Join(dir, "shot.png")})
	if err == nil {
		t.Fatal("expected non-PNG screenshot to be rejected")
	}
	if !strings.Contains(err.Error(), "not a PNG") {
		t.Fatalf("unexpected error: %v", err)
	}
}

// pngWriterCore installs a fake burnbox-core that writes a minimal PNG to the
// --screenshot path it receives, and returns the directory holding it.
func pngWriterCore(t *testing.T) string {
	t.Helper()
	dir := t.TempDir()
	script := `#!/bin/sh
shot=""
prev=""
for a in "$@"; do
  if [ "$prev" = "--screenshot" ]; then shot="$a"; fi
  prev="$a"
done
echo '{"status": "started", "pid": 1, "mount_point": "/tmp/burnbox-1"}'
if [ -n "$shot" ]; then printf '\211PNG\r\n\032\n' > "$shot"; fi
echo '{"status": "wiped", "pid": 1, "mount_point": "/tmp/burnbox-1"}'
`
	if err := os.WriteFile(filepath.Join(dir, "burnbox-core"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	fakeViewer := filepath.Join(dir, "firefox")
	if err := os.WriteFile(fakeViewer, []byte("#!/bin/sh\n"), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("BURNBOX_VIEWER", fakeViewer)
	return dir
}

// TestScreenshotSkipsXephyr: a --screenshot request is headless and must not
// start Xephyr or depend on the host DISPLAY, and must still produce a
// non-empty PNG artifact deterministically.
func TestScreenshotSkipsXephyr(t *testing.T) {
	_ = pngWriterCore(t)
	restore := replaceSetupXephyr(func() (string, *exec.Cmd) {
		t.Error("setupXephyr must not run for --screenshot requests")
		return ":0", nil
	})
	defer restore()

	// t.TempDir() is under /tmp, which the sandbox hides; use /var/tmp.
	shotDir, err := os.MkdirTemp("/var/tmp", "burnbox-shot-")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(shotDir)
	shot := filepath.Join(shotDir, "proof.png")
	if err := handleOpen([]string{"https://example.com", "--screenshot", shot}); err != nil {
		t.Fatalf("handleOpen: %v", err)
	}
	fi, err := os.Stat(shot)
	if err != nil || fi.Size() == 0 {
		t.Fatalf("screenshot not produced: %v", err)
	}
}

// TestScreenshotRejectsSandboxHiddenPath: /tmp and /home are overlaid inside
// the sandbox, so a PNG written there would be scrubbed before the host could
// see it. The path is rejected up front, before the core ever runs.
func TestScreenshotRejectsSandboxHiddenPath(t *testing.T) {
	for _, hidden := range []string{"/tmp/proof.png", "/home/someone/proof.png"} {
		t.Run(hidden, func(t *testing.T) {
			dir := t.TempDir()
			marker := filepath.Join(dir, "core-ran")
			script := "#!/bin/sh\ntouch " + marker + "\n"
			if err := os.WriteFile(filepath.Join(dir, "burnbox-core"), []byte(script), 0o755); err != nil {
				t.Fatal(err)
			}
			t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
			t.Setenv("BURNBOX_VIEWER", "/usr/bin/xdg-open")

			err := handleOpen([]string{"https://example.com", "--screenshot", hidden})
			if err == nil || !strings.Contains(err.Error(), "host-visible") {
				t.Fatalf("expected a host-visible path error, got %v", err)
			}
			if _, statErr := os.Stat(marker); !os.IsNotExist(statErr) {
				t.Fatal("burnbox-core must not run when the screenshot path is hidden")
			}
		})
	}
}

// TestScreenshotRealCoreHeadless produces a real Firefox headless screenshot
// through the real core. SKIPs honestly when the core or a native Firefox is
// not available.
func TestScreenshotRealCoreHeadless(t *testing.T) {
	if testing.Short() {
		t.Skip("short mode")
	}
	core := repoFile(t, filepath.Join("bin", "burnbox-core"))
	if _, err := os.Stat(core); err != nil {
		t.Skipf("SKIP: burnbox-core not built: %v", err)
	}
	firefox := nativeFirefox()
	if firefox == "" {
		t.Skip("SKIP: no native Firefox binary found")
	}

	dir, err := os.MkdirTemp("/var/tmp", "burnbox-shot-")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(dir)
	html := filepath.Join(dir, "tiny.html")
	if err := os.WriteFile(html, []byte("<!doctype html><title>BurnBox</title><h1>shot</h1>"), 0o644); err != nil {
		t.Fatal(err)
	}
	shot := filepath.Join(dir, "shot.png")

	t.Setenv("PATH", filepath.Dir(core)+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("BURNBOX_VIEWER", firefox)

	// Bounded: on timeout the core is signalled (its own scrub path), never
	// left running.
	done := make(chan error, 1)
	go func() { done <- handleOpen([]string{html, "--offline", "--screenshot", shot}) }()
	select {
	case err := <-done:
		if err != nil {
			t.Fatalf("handleOpen: %v", err)
		}
	case <-time.After(120 * time.Second):
		ForwardSignal(syscall.SIGTERM)
		<-done
		t.Fatal("headless screenshot session timed out")
	}

	fi, err := os.Stat(shot)
	if err != nil || fi.Size() == 0 {
		t.Fatalf("screenshot missing/empty: %v", err)
	}
	header := make([]byte, 8)
	file, err := os.Open(shot)
	if err != nil {
		t.Fatal(err)
	}
	defer file.Close()
	if n, _ := io.ReadFull(file, header); n < 8 || !bytes.Equal(header, []byte{137, 80, 78, 71, 13, 10, 26, 10}) {
		t.Fatalf("screenshot is not a PNG: %q", header)
	}
}

// nativeFirefox returns a native (ELF) Firefox path, or "".
func nativeFirefox() string {
	candidates := []string{
		"/snap/firefox/current/usr/lib/firefox/firefox",
		"/usr/lib/firefox/firefox",
		"/opt/firefox/firefox",
		"/usr/lib/firefox-esr/firefox-esr",
	}
	for _, path := range candidates {
		if isNativeELF(path) {
			return path
		}
	}
	return ""
}
