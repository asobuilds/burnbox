package cli

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

// TestIsDoctorAllPassed: the overall verdict is FAIL when any check fails.
func TestIsDoctorAllPassed(t *testing.T) {
	pass := []doctorCheckResult{{Name: "a", Passed: true}, {Name: "b", Passed: true}}
	if !IsDoctorAllPassed(pass) {
		t.Error("all-passing results must pass")
	}
	withFailure := append(pass, doctorCheckResult{Name: "c", Passed: false})
	if IsDoctorAllPassed(withFailure) {
		t.Error("a failing check must fail the overall verdict")
	}
}

// TestDoctorCheckFuncOverride: the testable probe override drives
// handleDoctor's exit status without touching the host.
func TestDoctorCheckFuncOverride(t *testing.T) {
	orig := ForTestDoctorCheck()
	defer ForTestSetDoctorCheck(orig)

	ForTestSetDoctorCheck(func() doctorCheckResult {
		return doctorCheckResult{Name: "mock", Passed: true}
	})
	if err := handleDoctor(nil); err != nil {
		t.Fatalf("passing mock must succeed: %v", err)
	}

	ForTestSetDoctorCheck(func() doctorCheckResult {
		return doctorCheckResult{Name: "mock", Passed: false}
	})
	if err := handleDoctor(nil); err == nil {
		t.Fatal("failing mock must return an error")
	}
}

// TestNetnsAccessProbeIsHonest: the probe must never claim a false PASS. When
// the core is missing it reports SKIP, and when it can run here the result is
// an explicit PASS detail or an honest SKIP with a reason.
func TestNetnsAccessProbeIsHonest(t *testing.T) {
	ok, detail := checkSlirpNetnsAccess()
	if !ok {
		t.Fatalf("probe must not hard-fail the doctor; got ok=false detail=%q", detail)
	}
	if !strings.HasPrefix(detail, "SKIP:") && !strings.Contains(detail, "/proc/") {
		t.Fatalf("probe detail is neither an honest SKIP nor a netns PASS: %q", detail)
	}
}

// TestViewerResolutionStatus: BURNBOX_VIEWER is reported back by findViewer,
// so the doctor's viewer status reflects the same resolution.
func TestViewerResolutionStatus(t *testing.T) {
	t.Setenv("BURNBOX_VIEWER", "/usr/bin/xdg-open")
	if got := findViewer(); got != "/usr/bin/xdg-open" {
		t.Fatalf("findViewer() = %q, want the override", got)
	}
}

// TestChildPIDInMissingTask: a nonexistent parent yields 0 instead of a panic.
func TestChildPIDInMissingTask(t *testing.T) {
	if got := childPIDIn(t.TempDir(), 424242); got != 0 {
		t.Fatalf("childPIDIn for a missing task = %d, want 0", got)
	}
}

// burnboxWorkspaces snapshots the current /dev/shm/burnbox-* entries so a
// test can assert that a probe leaves nothing new behind.
func burnboxWorkspaces(t *testing.T) map[string]bool {
	t.Helper()
	entries := map[string]bool{}
	matches, _ := filepath.Glob(filepath.Join("/dev/shm", "burnbox-*"))
	for _, match := range matches {
		entries[filepath.Base(match)] = true
	}
	return entries
}

func assertNoNewWorkspaces(t *testing.T, baseline map[string]bool, detail string) {
	t.Helper()
	for name := range burnboxWorkspaces(t) {
		if !baseline[name] {
			t.Errorf("probe leaked workspace /dev/shm/%s (detail: %s)", name, detail)
		}
	}
}

// TestNetnsProbeNeverLeaksWorkspace: the probe's fake core creates a
// /dev/shm/burnbox-<pid> workspace and only removes it on SIGTERM (like the
// real core's scrub). A SIGKILL-only teardown would leak it and fail here.
func TestNetnsProbeNeverLeaksWorkspace(t *testing.T) {
	dir := t.TempDir()
	script := `#!/bin/sh
mkdir -p "/dev/shm/burnbox-$$"
echo "{\"status\": \"started\", \"pid\": $$, \"mount_point\": \"/dev/shm/burnbox-$$\"}"
trap 'rm -rf "/dev/shm/burnbox-$$"; exit 1' TERM
while :; do sleep 0.1; done
`
	if err := os.WriteFile(filepath.Join(dir, "burnbox-core"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	baseline := burnboxWorkspaces(t)
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))

	ok, detail := checkSlirpNetnsAccess()
	if !ok {
		t.Fatalf("probe reported a failure: %s", detail)
	}
	assertNoNewWorkspaces(t, baseline, detail)
}

// TestNetnsProbeWithRealCoreLeavesNoWorkspace runs the probe against the real
// core (when built) and asserts the workspace is scrubbed before it returns.
func TestNetnsProbeWithRealCoreLeavesNoWorkspace(t *testing.T) {
	core := repoFile(t, filepath.Join("bin", "burnbox-core"))
	if _, err := os.Stat(core); err != nil {
		t.Skipf("SKIP: burnbox-core not built: %v", err)
	}
	baseline := burnboxWorkspaces(t)
	t.Setenv("PATH", filepath.Dir(core)+string(os.PathListSeparator)+os.Getenv("PATH"))

	ok, detail := checkSlirpNetnsAccess()
	if !ok {
		t.Fatalf("probe reported a failure: %s", detail)
	}
	assertNoNewWorkspaces(t, baseline, detail)
}

// TestAppArmorMountDeniedDetection: the attachment check must recognise the
// core's /dev/shm fallback warning as a missing/unloaded profile and not treat
// unrelated stderr lines as a mount denial.
func TestAppArmorMountDeniedDetection(t *testing.T) {
	if !appArmorMountDenied("burnbox-core: tmpfs mount denied by host policy; using /dev/shm RAM workspace fallback") {
		t.Error("fallback warning must be detected as a mount denial")
	}
	if appArmorMountDenied("burnbox-core: landlock: ABI 8 active") {
		t.Error("unrelated stderr must not be reported as a mount denial")
	}
}

// TestAppArmorAttachmentProbeIsInformative: the probe runs against the real
// core when built, never leaks its workspace, and either passes with probe
// evidence or fails with explicit reload/verify-manually instructions.
func TestAppArmorAttachmentProbeIsInformative(t *testing.T) {
	core := repoFile(t, filepath.Join("bin", "burnbox-core"))
	if _, err := os.Stat(core); err != nil {
		t.Skipf("SKIP: burnbox-core not built: %v", err)
	}
	t.Setenv("PATH", filepath.Dir(core)+string(os.PathListSeparator)+os.Getenv("PATH"))
	baseline := burnboxWorkspaces(t)

	ok, detail := checkAppArmorProfileAttachment()
	assertNoNewWorkspaces(t, baseline, detail)
	if ok {
		if !strings.Contains(detail, "userns_create probe") && !strings.Contains(detail, "SKIP:") {
			t.Fatalf("passing attachment check must mention the probe result: %q", detail)
		}
	} else {
		if !strings.Contains(detail, "apparmor_parser -r") {
			t.Fatalf("failing attachment check must include the reload command: %q", detail)
		}
		if os.Geteuid() != 0 && !strings.Contains(detail, "verify manually") {
			t.Fatalf("unprivileged failing attachment check must include verify-manually instructions: %q", detail)
		}
	}
}

// TestProbeTeardownReportsSurvivingWorkspace: a core that ignores SIGTERM is
// killed after the (shortened) timeout, and the surviving workspace is
// reported as an error instead of being leaked silently.
func TestProbeTeardownReportsSurvivingWorkspace(t *testing.T) {
	cmd := exec.Command("sh", "-c", `trap "" TERM; sleep 30`)
	if err := cmd.Start(); err != nil {
		t.Fatal(err)
	}
	workspace := filepath.Join("/dev/shm", "burnbox-teardown-test")
	if err := os.MkdirAll(workspace, 0o700); err != nil {
		t.Fatal(err)
	}
	defer os.RemoveAll(workspace)

	old := probeCleanupTimeout
	probeCleanupTimeout = 300 * time.Millisecond
	defer func() { probeCleanupTimeout = old }()

	err := stopProbeSession(cmd.Process, cmd.Wait, workspace)
	if err == nil || !strings.Contains(err.Error(), workspace) {
		t.Fatalf("expected a workspace-survival error naming %s, got %v", workspace, err)
	}
}
