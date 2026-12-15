package cli

import (
	"strings"
	"testing"
)

// TestSanitizeCoreEnvStripsAgentsAndSession: credentials for host agents and
// the session bus must never reach the sandbox.
func TestSanitizeCoreEnvStripsAgentsAndSession(t *testing.T) {
	env := []string{
		"SSH_AUTH_SOCK=/run/user/1000/ssh-agent.socket",
		"DBUS_SESSION_BUS_ADDRESS=unix:path=/run/user/1000/bus",
		"GPG_AGENT_INFO=/run/user/1000/gnupg/S.gpg-agent:0:1",
		"XDG_RUNTIME_DIR=/run/user/1000",
		"PATH=/usr/bin",
	}
	joined := strings.Join(sanitizeCoreEnv(env, ":99"), "\n")
	for _, banned := range []string{"SSH_AUTH_SOCK", "DBUS_SESSION_BUS_ADDRESS", "GPG_AGENT_INFO"} {
		if strings.Contains(joined, banned) {
			t.Errorf("agent/session variable %q leaked:\n%s", banned, joined)
		}
	}
	if !strings.Contains(joined, "XDG_RUNTIME_DIR=/run/user/1000") {
		t.Errorf("unrelated variable dropped:\n%s", joined)
	}
}

// TestSanitizeCoreEnvProxyMatrix: every proxy spelling is dropped by default
// and preserved only with BURNBOX_PRESERVE_PROXY=1.
func TestSanitizeCoreEnvProxyMatrix(t *testing.T) {
	proxyVars := []string{
		"http_proxy=http://p:1", "https_proxy=http://p:1", "all_proxy=socks5://p:2",
		"no_proxy=localhost", "HTTP_PROXY=http://p:1", "HTTPS_PROXY=http://p:1",
		"ALL_PROXY=socks5://p:2", "NO_PROXY=localhost",
	}
	joined := strings.Join(sanitizeCoreEnv(proxyVars, ":99"), "\n")
	for _, entry := range proxyVars {
		key := strings.SplitN(entry, "=", 2)[0]
		if strings.Contains(joined, key+"=") {
			t.Errorf("proxy %q not stripped by default", key)
		}
	}

	preserved := strings.Join(sanitizeCoreEnv(append([]string{"BURNBOX_PRESERVE_PROXY=1"}, proxyVars...), ":99"), "\n")
	for _, entry := range proxyVars {
		if !strings.Contains(preserved, entry) {
			t.Errorf("proxy %q not preserved on request", entry)
		}
	}
}

// TestSanitizeCoreEnvForcesX11: the sandbox always gets x11 hints and a single
// replaced DISPLAY, regardless of the host session type.
func TestSanitizeCoreEnvForcesX11(t *testing.T) {
	env := []string{"DISPLAY=:0", "DISPLAY=:1", "WAYLAND_DISPLAY=wayland-0", "XDG_SESSION_TYPE=wayland"}
	got := sanitizeCoreEnv(env, ":99")
	joined := strings.Join(got, "\n")
	if strings.Count(joined, "DISPLAY=") != 1 || !strings.Contains(joined, "DISPLAY=:99") {
		t.Fatalf("DISPLAY not replaced exactly once:\n%s", joined)
	}
	for _, want := range []string{"XDG_SESSION_TYPE=x11", "GDK_BACKEND=x11", "QT_QPA_PLATFORM=xcb"} {
		if !strings.Contains(joined, want) {
			t.Errorf("missing %q:\n%s", want, joined)
		}
	}
	if strings.Contains(joined, "WAYLAND_DISPLAY") {
		t.Errorf("WAYLAND_DISPLAY leaked:\n%s", joined)
	}
}
