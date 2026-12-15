package cli

import (
	"os"
	"path/filepath"
	"strconv"
	"strings"
	"testing"
)

// TestScanWorkspacesClassifiesActiveAndStale: a workspace whose PID is alive is
// "active"; one owned by a dead PID is "stale".
func TestScanWorkspacesClassifiesActiveAndStale(t *testing.T) {
	root := t.TempDir()
	live := os.Getpid()
	dead := 1 << 30 // far beyond any real PID
	for _, pid := range []int{live, dead} {
		if err := os.Mkdir(filepath.Join(root, "burnbox-"+strconv.Itoa(pid)), 0o700); err != nil {
			t.Fatal(err)
		}
	}

	if got := sessionState(live); got != "active" {
		t.Errorf("live pid state = %q, want active", got)
	}
	if got := sessionState(dead); got != "stale" {
		t.Errorf("dead pid state = %q, want stale", got)
	}

	sessions, err := scanWorkspaces(root)
	if err != nil {
		t.Fatal(err)
	}
	if len(sessions) != 2 {
		t.Fatalf("expected 2 workspaces, got %d", len(sessions))
	}
}

// TestValidateKillTargetPIDReuse: a live PID that is no longer burnbox-core
// (recycled by an unrelated program) must never be signalled.
func TestValidateKillTargetPIDReuse(t *testing.T) {
	root := t.TempDir()
	pid := os.Getpid()
	if err := os.Mkdir(filepath.Join(root, "burnbox-"+strconv.Itoa(pid)), 0o700); err != nil {
		t.Fatal(err)
	}

	// Recycled PID: alive, but not a burnbox-core executable.
	err := validateKillTarget(root, pid, func(int) bool { return false })
	if err == nil || !strings.Contains(err.Error(), "no longer a burnbox-core process") {
		t.Fatalf("expected PID-reuse refusal, got %v", err)
	}

	// Genuine burnbox-core owner: accepted.
	if err := validateKillTarget(root, pid, func(int) bool { return true }); err != nil {
		t.Fatalf("genuine owner rejected: %v", err)
	}
}

// TestValidateKillTargetStaleAndUnknown: a dead owner and a PID with no
// workspace are both refused.
func TestValidateKillTargetStaleAndUnknown(t *testing.T) {
	root := t.TempDir()
	dead := 1 << 30
	if err := os.Mkdir(filepath.Join(root, "burnbox-"+strconv.Itoa(dead)), 0o700); err != nil {
		t.Fatal(err)
	}

	if err := validateKillTarget(root, dead, func(int) bool { return true }); err == nil ||
		!strings.Contains(err.Error(), "stale") {
		t.Fatalf("expected stale refusal, got %v", err)
	}
	if err := validateKillTarget(root, dead+1, func(int) bool { return true }); err == nil ||
		!strings.Contains(err.Error(), "no active BurnBox session") {
		t.Fatalf("expected unknown-session refusal, got %v", err)
	}
}

// TestIsBurnboxCoreMatchesName: the identity check matches the executable
// basename so an installed core at any path is recognized, while other
// executables are not.
func TestIsBurnboxCoreMatchesName(t *testing.T) {
	root := t.TempDir()
	entry := filepath.Join(root, strconv.Itoa(os.Getpid()))
	if err := os.MkdirAll(entry, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("/usr/local/bin/burnbox-core", filepath.Join(entry, "exe")); err != nil {
		t.Skipf("cannot create exe symlink: %v", err)
	}
	if !isBurnboxCoreIn(root, os.Getpid()) {
		t.Error("burnbox-core executable not recognized")
	}

	if err := os.Remove(filepath.Join(entry, "exe")); err != nil {
		t.Fatal(err)
	}
	if err := os.Symlink("/usr/bin/bash", filepath.Join(entry, "exe")); err != nil {
		t.Fatal(err)
	}
	if isBurnboxCoreIn(root, os.Getpid()) {
		t.Error("unrelated executable accepted as burnbox-core")
	}
}
