package cli

import (
	"strings"
	"testing"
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
