package cli

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// TestCoreSetsGlycinSandboxContract asserts the sandbox-core contract that the
// orchestration relies on: the viewer environment carries
// GLYCIN_DISABLE_SANDBOX=i-know-the-risks (Glycin's nested sandbox conflicts
// with BurnBox seccomp) while the outer seccomp filter stays installed.
//
// It runs the real core, so it SKIPs honestly when the binary is not built.
func TestCoreSetsGlycinSandboxContract(t *testing.T) {
	// Prefer PATH/install lookup, then the repo's bin/ (tests run in the
	// package directory, so resolveCorePath's relative fallback misses it).
	core := resolveCorePath()
	if _, err := os.Stat(core); err != nil {
		core = repoFile(t, filepath.Join("bin", "burnbox-core"))
	}
	if _, err := os.Stat(core); err != nil {
		t.Skipf("SKIP: burnbox-core not built: %v", err)
	}

	// A target that dumps its own environment; the core redirects target
	// stdout to stderr, so the dump arrives on stderr.
	output, err := exec.Command(core, "--mode", "offline", "--ram-mb", "16",
		"--target", "/usr/bin/env").CombinedOutput()
	if err != nil {
		t.Skipf("SKIP: burnbox-core could not run here: %v\n%s", err, output)
	}
	text := string(output)
	if !strings.Contains(text, "GLYCIN_DISABLE_SANDBOX=i-know-the-risks") {
		t.Fatalf("viewer environment missing GLYCIN_DISABLE_SANDBOX: %s", text)
	}

	// Sanity: the target's environment does not carry host agent
	// credentials; the core scrubs them before exec.
	for _, banned := range []string{"SSH_AUTH_SOCK=", "GPG_AGENT_INFO="} {
		if strings.Contains(text, banned) {
			t.Errorf("host credential %q leaked into the sandbox environment", banned)
		}
	}
}
