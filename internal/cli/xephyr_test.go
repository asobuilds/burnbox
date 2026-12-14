package cli

import (
	"net"
	"os"
	"path/filepath"
	"strconv"
	"testing"
	"time"
)

func TestChooseXephyrDisplayFreeWhenNoLock(t *testing.T) {
	dir := t.TempDir()
	lock := func(n int) string { return filepath.Join(dir, "X"+strconv.Itoa(n)+"-lock") }
	sock := func(n int) string { return filepath.Join(dir, "X"+strconv.Itoa(n)) }
	if got := chooseXephyrDisplay(99, lock, sock, func(int) bool { return false }); got != 99 {
		t.Fatalf("expected free display 99, got %d", got)
	}
}

func TestChooseXephyrDisplayRecoversStaleLock(t *testing.T) {
	dir := t.TempDir()
	lock := func(n int) string { return filepath.Join(dir, "X"+strconv.Itoa(n)+"-lock") }
	sock := func(n int) string { return filepath.Join(dir, "X"+strconv.Itoa(n)) }

	// A lock left by a dead X server, plus its stale socket.
	if err := os.WriteFile(lock(99), []byte("999999\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(sock(99), nil, 0o644); err != nil {
		t.Fatal(err)
	}

	got := chooseXephyrDisplay(99, lock, sock, func(int) bool { return false })
	if got != 99 {
		t.Fatalf("stale display should be reused: got %d", got)
	}
	if _, err := os.Stat(lock(99)); !os.IsNotExist(err) {
		t.Errorf("stale lock not removed: %v", err)
	}
	if _, err := os.Stat(sock(99)); !os.IsNotExist(err) {
		t.Errorf("stale socket not removed: %v", err)
	}
}

func TestChooseXephyrDisplaySkipsLiveHolder(t *testing.T) {
	dir := t.TempDir()
	lock := func(n int) string { return filepath.Join(dir, "X"+strconv.Itoa(n)+"-lock") }
	sock := func(n int) string { return filepath.Join(dir, "X"+strconv.Itoa(n)) }

	if err := os.WriteFile(lock(99), []byte("42\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	got := chooseXephyrDisplay(99, lock, sock, func(pid int) bool { return pid == 42 })
	if got != 100 {
		t.Fatalf("live holder on :99 must be skipped: got %d", got)
	}
	// The live lock is untouched.
	if _, err := os.Stat(lock(99)); err != nil {
		t.Errorf("live lock was removed: %v", err)
	}
}

func TestWaitForXSocketAcceptsConnections(t *testing.T) {
	dir := t.TempDir()
	socketPath := filepath.Join(dir, "X99")

	// A plain file is not an accepting socket.
	if err := os.WriteFile(socketPath, nil, 0o644); err != nil {
		t.Fatal(err)
	}
	if waitForXSocket(socketPath, 300*time.Millisecond) {
		t.Fatal("plain file must not be treated as a live display")
	}
	_ = os.Remove(socketPath)

	// A real unix listener is accepted.
	listener, err := net.Listen("unix", socketPath)
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()
	if !waitForXSocket(socketPath, 2*time.Second) {
		t.Fatal("expected the listening socket to be detected")
	}
}
