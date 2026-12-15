package cli

import (
	"net"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"syscall"
	"testing"
	"time"
)

// spawnSleep starts a real child process that lives until killed, so the
// stopper's process-kill branch is exercised for real.
func spawnSleep(t *testing.T) *exec.Cmd {
	t.Helper()
	cmd := exec.Command("sleep", "30")
	if err := cmd.Start(); err != nil {
		t.Fatalf("spawn sleep: %v", err)
	}
	return cmd
}

func waitGone(t *testing.T, cmd *exec.Cmd) {
	t.Helper()
	done := make(chan struct{})
	go func() {
		_ = cmd.Wait()
		close(done)
	}()
	select {
	case <-done:
	case <-time.After(5 * time.Second):
		t.Fatal("Xephyr stand-in was not terminated")
	}
}

// TestXephyrStopperKillsAndRemovesOwnLock: the normal-return path kills the
// process and removes the lock/socket that carry this session's PID.
func TestXephyrStopperKillsAndRemovesOwnLock(t *testing.T) {
	dir := t.TempDir()
	lock := filepath.Join(dir, "X99-lock")
	sock := filepath.Join(dir, "X99")
	cmd := spawnSleep(t)
	if err := os.WriteFile(lock, []byte(strconv.Itoa(cmd.Process.Pid)+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(sock, nil, 0o644); err != nil {
		t.Fatal(err)
	}

	stop := newXephyrStopperAt(cmd, lock, sock, cmd.Process.Pid)
	stop()
	waitGone(t, cmd)

	if _, err := os.Stat(lock); !os.IsNotExist(err) {
		t.Errorf("own lock not removed: %v", err)
	}
	if _, err := os.Stat(sock); !os.IsNotExist(err) {
		t.Errorf("own socket not removed: %v", err)
	}
}

// TestXephyrStopperNeverKillsUnrelated: a lock owned by another PID (a live
// concurrent Xephyr) must be left untouched.
func TestXephyrStopperNeverKillsUnrelated(t *testing.T) {
	dir := t.TempDir()
	lock := filepath.Join(dir, "X99-lock")
	sock := filepath.Join(dir, "X99")
	unrelated := spawnSleep(t)
	defer func() {
		_ = unrelated.Process.Kill()
		_, _ = unrelated.Process.Wait()
	}()
	if err := os.WriteFile(lock, []byte(strconv.Itoa(unrelated.Process.Pid)+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(sock, nil, 0o644); err != nil {
		t.Fatal(err)
	}

	own := spawnSleep(t)
	stop := newXephyrStopperAt(own, lock, sock, own.Process.Pid)
	stop()
	waitGone(t, own)

	if _, err := os.Stat(lock); err != nil {
		t.Errorf("unrelated lock was removed: %v", err)
	}
	if _, err := os.Stat(sock); err != nil {
		t.Errorf("unrelated socket was removed: %v", err)
	}
	// The unrelated process is still alive: signal 0 succeeds only for a
	// process that exists.
	if err := syscall.Kill(unrelated.Process.Pid, 0); err != nil {
		t.Errorf("unrelated process was killed: %v", err)
	}
}

// TestXephyrStopperIsIdempotent: concurrent/deferred double invocation runs
// the body exactly once (sync.Once), so a signal handler plus defer is safe.
func TestXephyrStopperIsIdempotent(t *testing.T) {
	dir := t.TempDir()
	lock := filepath.Join(dir, "X99-lock")
	cmd := spawnSleep(t)
	if err := os.WriteFile(lock, []byte(strconv.Itoa(cmd.Process.Pid)+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	stop := newXephyrStopperAt(cmd, lock, filepath.Join(dir, "X99"), cmd.Process.Pid)
	stop()
	stop() // must not panic or block on a second Wait
	waitGone(t, cmd)
}

// TestXephyrStopperRunsOnErrorReturn: the stopper is a defer, so it must run
// when the surrounding function returns an error too.
func TestXephyrStopperRunsOnErrorReturn(t *testing.T) {
	dir := t.TempDir()
	lock := filepath.Join(dir, "X99-lock")
	cmd := spawnSleep(t)
	if err := os.WriteFile(lock, []byte(strconv.Itoa(cmd.Process.Pid)+"\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	func() error {
		stop := newXephyrStopperAt(cmd, lock, filepath.Join(dir, "X99"), cmd.Process.Pid)
		defer stop()
		return os.ErrInvalid
	}()
	waitGone(t, cmd)
	if _, err := os.Stat(lock); !os.IsNotExist(err) {
		t.Errorf("lock not removed on error return: %v", err)
	}
}

// TestXephyrLockStatusStates: the doctor lock report distinguishes free,
// live-pid and stale-lock displays.
func TestXephyrLockStatusStates(t *testing.T) {
	dir := t.TempDir()
	lock := func(n int) string { return filepath.Join(dir, "X"+strconv.Itoa(n)+"-lock") }
	alive := func(pid int) bool { return pid == 42 }

	if got := xephyrLockStatusFrom(lock, alive); got != "display :99 free" {
		t.Fatalf("free state = %q", got)
	}
	if err := os.WriteFile(lock(99), []byte("42\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if got := xephyrLockStatusFrom(lock, alive); got != "display :99 held by live pid 42" {
		t.Fatalf("live state = %q", got)
	}
	if err := os.WriteFile(lock(99), []byte("777777\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if got := xephyrLockStatusFrom(lock, alive); got != "display :99 has a stale lock (pid 777777 not running)" {
		t.Fatalf("stale state = %q", got)
	}
}

// TestRemoveDisplayFilesIfOwned: the stale lock/socket are removed only when
// the lock still names our Xephyr PID, so a concurrent server is never hit.
func TestRemoveDisplayFilesIfOwned(t *testing.T) {
	dir := t.TempDir()
	lock := filepath.Join(dir, "X99-lock")
	sock := filepath.Join(dir, "X99")
	if err := os.WriteFile(lock, []byte("42\n"), 0o644); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(sock, nil, 0o644); err != nil {
		t.Fatal(err)
	}

	// Not ours: nothing is removed.
	removeDisplayFilesIfOwned(lock, sock, 43)
	if _, err := os.Stat(lock); err != nil {
		t.Errorf("foreign lock was removed: %v", err)
	}
	if _, err := os.Stat(sock); err != nil {
		t.Errorf("foreign socket was removed: %v", err)
	}

	// Ours: both are removed.
	removeDisplayFilesIfOwned(lock, sock, 42)
	if _, err := os.Stat(lock); !os.IsNotExist(err) {
		t.Errorf("own lock not removed: %v", err)
	}
	if _, err := os.Stat(sock); !os.IsNotExist(err) {
		t.Errorf("own socket not removed: %v", err)
	}
}

// TestChooseXephyrDisplayRemovesStaleSocketWithoutLock: a socket file with no
// lock file is stale (a server holds the lock before binding); it is removed so
// the display is reusable and Xephyr does not fail to open :99.
func TestChooseXephyrDisplayRemovesStaleSocketWithoutLock(t *testing.T) {
	dir := t.TempDir()
	lock := func(n int) string { return filepath.Join(dir, "X"+strconv.Itoa(n)+"-lock") }
	sock := func(n int) string { return filepath.Join(dir, "X"+strconv.Itoa(n)) }
	if err := os.WriteFile(sock(99), nil, 0o644); err != nil {
		t.Fatal(err)
	}

	if got := chooseXephyrDisplay(99, lock, sock, func(int) bool { return false }, nil); got != 99 {
		t.Fatalf("expected display 99, got %d", got)
	}
	if _, err := os.Stat(sock(99)); !os.IsNotExist(err) {
		t.Errorf("stale socket not removed: %v", err)
	}
}

// TestChooseXephyrDisplaySkipsAcceptingSocketWithoutLock: a socket that still
// accepts connections is in use even without a lock file, so it is skipped.
func TestChooseXephyrDisplaySkipsAcceptingSocketWithoutLock(t *testing.T) {
	dir := t.TempDir()
	lock := func(n int) string { return filepath.Join(dir, "X"+strconv.Itoa(n)+"-lock") }
	sock := func(n int) string { return filepath.Join(dir, "X"+strconv.Itoa(n)) }

	listener, err := net.Listen("unix", sock(99))
	if err != nil {
		t.Fatal(err)
	}
	defer listener.Close()

	if got := chooseXephyrDisplay(99, lock, sock, func(int) bool { return false }, nil); got != 100 {
		t.Fatalf("accepting socket on :99 must be skipped: got %d", got)
	}
	if _, err := os.Stat(sock(99)); err != nil {
		t.Errorf("live socket was removed: %v", err)
	}
}
