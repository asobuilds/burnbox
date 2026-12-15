package cli

import (
	"bytes"
	"fmt"
	"os"
	"path/filepath"
	"strings"
	"syscall"
	"testing"
	"time"
)

// minimalPDF returns a valid one-page PDF 1.4 document with a correct xref
// table, so a real viewer actually renders it.
func minimalPDF() []byte {
	objects := []string{
		"1 0 obj\n<< /Type /Catalog /Pages 2 0 R >>\nendobj\n",
		"2 0 obj\n<< /Type /Pages /Kids [3 0 R] /Count 1 >>\nendobj\n",
		"3 0 obj\n<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 200] >>\nendobj\n",
	}
	var doc strings.Builder
	doc.WriteString("%PDF-1.4\n")
	offsets := make([]int, 0, len(objects))
	for _, object := range objects {
		offsets = append(offsets, doc.Len())
		doc.WriteString(object)
	}
	xref := doc.Len()
	fmt.Fprintf(&doc, "xref\n0 %d\n0000000000 65535 f \n", len(objects)+1)
	for _, offset := range offsets {
		fmt.Fprintf(&doc, "%010d 00000 n \n", offset)
	}
	fmt.Fprintf(&doc, "trailer\n<< /Size %d /Root 1 0 R >>\nstartxref\n%d\n%%%%EOF\n", len(objects)+1, xref)
	return []byte(doc.String())
}

func assertPNG(t *testing.T, path string) {
	t.Helper()
	data, err := os.ReadFile(path)
	if err != nil || len(data) == 0 {
		t.Fatalf("screenshot missing/empty (%s): %v", path, err)
	}
	if !bytes.HasPrefix(data, []byte{137, 80, 78, 71, 13, 10, 26, 10}) {
		t.Fatalf("screenshot is not a PNG: %q", data[:8])
	}
}

// TestPDFViewerNoGlycinChannelError opens a valid PDF through real Firefox in
// the sandbox. The run uses Firefox's headless screenshot mode, which renders
// the document and then closes Firefox normally (exit 0), so the whole path is
// deterministic. It asserts exit 0, a real rendered page PNG, and no Glycin
// channel error (the nested glycin sandbox can never start under BurnBox
// seccomp; the core supplies a bwrap compat stub so glycin degrades cleanly).
//
// SKIPs honestly when the core is not built or no native Firefox exists.
func TestPDFViewerNoGlycinChannelError(t *testing.T) {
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

	// t.TempDir() is under /tmp, which the sandbox hides; screenshot paths
	// must be host-visible.
	dir, err := os.MkdirTemp("/var/tmp", "burnbox-pdf-")
	if err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(dir)
	pdf := filepath.Join(dir, "minimal.pdf")
	if err := os.WriteFile(pdf, minimalPDF(), 0o644); err != nil {
		t.Fatal(err)
	}
	shot := filepath.Join(dir, "page.png")

	t.Setenv("PATH", filepath.Dir(core)+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("BURNBOX_VIEWER", firefox)

	var runErr error
	stderr := captureStderr(t, func() {
		done := make(chan error, 1)
		go func() { done <- handleOpen([]string{pdf, "--offline", "--screenshot", shot}) }()
		select {
		case runErr = <-done:
		case <-time.After(120 * time.Second):
			ForwardSignal(syscall.SIGTERM)
			runErr = <-done
			t.Error("PDF viewer session timed out")
		}
	})

	if runErr != nil {
		t.Fatalf("PDF open must exit 0 on normal Firefox close: %v\nstderr: %s", runErr, stderr)
	}
	if strings.Contains(strings.ToLower(stderr), "channel error") {
		t.Fatalf("Glycin channel error surfaced:\n%s", stderr)
	}
	assertPNG(t, shot)
}
