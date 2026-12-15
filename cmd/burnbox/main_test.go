package main

import (
	"os"
	"syscall"
	"testing"

	"burnbox/internal/cli"
)

// TestSignalExitCode: forwarded termination signals map to the conventional
// 128+signal shell codes instead of 0.
func TestSignalExitCode(t *testing.T) {
	cases := []struct {
		sig  os.Signal
		want int
	}{
		{os.Interrupt, 130},
		{syscall.SIGTERM, 143},
	}
	for _, tc := range cases {
		if got := signalExitCode(tc.sig); got != tc.want {
			t.Errorf("signalExitCode(%v) = %d, want %d", tc.sig, got, tc.want)
		}
	}
}

// TestForwardSignalWithoutCore: with no running core, forwarding reports false
// so main falls back to exiting with the conventional signal code.
func TestForwardSignalWithoutCore(t *testing.T) {
	if cli.ForwardSignal(syscall.SIGTERM) {
		t.Fatal("ForwardSignal must report false when no core is running")
	}
}
