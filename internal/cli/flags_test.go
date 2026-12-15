package cli

import (
	"os"
	"os/exec"
	"path/filepath"
	"strings"
	"testing"
)

// recordingCore installs a fake burnbox-core that appends its argument vector
// to argsFile, emits the two JSON contract lines, and exits 0.
func recordingCore(t *testing.T) (argsFile string) {
	t.Helper()
	dir := t.TempDir()
	argsFile = filepath.Join(dir, "args.txt")
	script := `#!/bin/sh
printf '%s\n' "$*" >> "` + argsFile + `"
echo '{"status": "started", "pid": 1, "mount_point": "/tmp/burnbox-1"}'
echo '{"status": "wiped", "pid": 1, "mount_point": "/tmp/burnbox-1"}'
`
	if err := os.WriteFile(filepath.Join(dir, "burnbox-core"), []byte(script), 0o755); err != nil {
		t.Fatal(err)
	}
	t.Setenv("PATH", dir+string(os.PathListSeparator)+os.Getenv("PATH"))
	t.Setenv("BURNBOX_VIEWER", "/usr/bin/xdg-open")
	restore := replaceSetupXephyr(func() (string, *exec.Cmd) { return ":0", nil })
	t.Cleanup(restore)
	return argsFile
}

func recordedArgs(t *testing.T, argsFile string) string {
	t.Helper()
	data, err := os.ReadFile(argsFile)
	if err != nil {
		t.Fatalf("fake core was not invoked: %v", err)
	}
	return strings.TrimSpace(string(data))
}

// TestHandleOpenFlagTranslation: --offline/--online and --ram are translated
// into the core's --mode/--ram-mb flags, with the last flag winning.
func TestHandleOpenFlagTranslation(t *testing.T) {
	cases := []struct {
		name string
		args []string
		want []string
	}{
		{"offline", []string{"https://e.com", "--offline"}, []string{"--mode offline", "--ram-mb 512"}},
		{"online overrides", []string{"https://e.com", "--offline", "--online"}, []string{"--mode online"}},
		{"short offline", []string{"https://e.com", "-o"}, []string{"--mode offline"}},
		{"ram", []string{"https://e.com", "--ram", "256"}, []string{"--ram-mb 256"}},
		{"short ram", []string{"https://e.com", "-r", "128"}, []string{"--ram-mb 128"}},
	}
	for _, tc := range cases {
		t.Run(tc.name, func(t *testing.T) {
			argsFile := recordingCore(t)
			if err := handleOpen(tc.args); err != nil {
				t.Fatalf("handleOpen: %v", err)
			}
			got := recordedArgs(t, argsFile)
			for _, want := range tc.want {
				if !strings.Contains(got, want) {
					t.Fatalf("core args %q missing %q", got, want)
				}
			}
		})
	}
}

// TestHandleOpenRejectsInvalidRam: a non-integer --ram value fails before the
// core is ever started.
func TestHandleOpenRejectsInvalidRam(t *testing.T) {
	argsFile := recordingCore(t)
	err := handleOpen([]string{"https://e.com", "--ram", "lots"})
	if err == nil || !strings.Contains(err.Error(), "--ram requires a valid integer") {
		t.Fatalf("expected ram validation error, got %v", err)
	}
	if _, statErr := os.Stat(argsFile); !os.IsNotExist(statErr) {
		t.Fatalf("core must not run with an invalid --ram (args file exists)")
	}
}

// TestHandleOpenMultipleCopyInFlags: each --copy-in on the CLI becomes its own
// --copy-in flag for the core (ArgAction::Append consumes one value each).
func TestHandleOpenMultipleCopyInFlags(t *testing.T) {
	argsFile := recordingCore(t)
	err := handleOpen([]string{
		"/host/main.pdf",
		"--copy-in", "/host/one.txt",
		"--copy-in", "/host/two.txt",
	})
	if err != nil {
		t.Fatalf("handleOpen: %v", err)
	}
	got := recordedArgs(t, argsFile)
	if strings.Count(got, "--copy-in") != 3 {
		t.Fatalf("expected one --copy-in per staged file (2 + target): %q", got)
	}
	if !strings.Contains(got, "--copy-in /host/one.txt --copy-in /host/two.txt --copy-in /host/main.pdf") {
		t.Fatalf("copy-in paths not emitted individually: %q", got)
	}
}

// TestHandleOpenLocalFileAutoStaging: a local file target is staged by the
// orchestrator itself (basename preserved) and passed to the viewer as the
// basename, not as --target.
func TestHandleOpenLocalFileAutoStaging(t *testing.T) {
	argsFile := recordingCore(t)
	if err := handleOpen([]string{"/host/report.pdf"}); err != nil {
		t.Fatalf("handleOpen: %v", err)
	}
	got := recordedArgs(t, argsFile)
	if !strings.Contains(got, "--copy-in /host/report.pdf") {
		t.Fatalf("target not auto-staged: %q", got)
	}
	if strings.Contains(got, "--target /host/report.pdf") {
		t.Fatalf("file passed as raw --target: %q", got)
	}
	if !strings.HasSuffix(got, "report.pdf") {
		t.Fatalf("viewer did not receive the staged basename: %q", got)
	}
}

// TestHandleOpenCLIOverridesConfig: a config default is used when no flag is
// given, and an explicit CLI flag wins over it.
func TestHandleOpenCLIOverridesConfig(t *testing.T) {
	cfgPath := filepath.Join(t.TempDir(), "config.toml")
	if err := os.WriteFile(cfgPath, []byte("mode = \"offline\"\nram_mb = 64\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("BURNBOX_CONFIG", cfgPath)

	argsFile := recordingCore(t)
	if err := handleOpen([]string{"https://e.com"}); err != nil {
		t.Fatal(err)
	}
	got := recordedArgs(t, argsFile)
	if !strings.Contains(got, "--mode offline") || !strings.Contains(got, "--ram-mb 64") {
		t.Fatalf("config defaults not applied: %q", got)
	}

	argsFile = recordingCore(t)
	if err := handleOpen([]string{"https://e.com", "--online", "--ram", "128"}); err != nil {
		t.Fatal(err)
	}
	got = recordedArgs(t, argsFile)
	if !strings.Contains(got, "--mode online") || !strings.Contains(got, "--ram-mb 128") {
		t.Fatalf("CLI flags did not override config: %q", got)
	}
}
