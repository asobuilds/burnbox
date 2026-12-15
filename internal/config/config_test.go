package config

import (
	"os"
	"path/filepath"
	"testing"
)

func writeConfig(t *testing.T, name, content string) string {
	t.Helper()
	dir := t.TempDir()
	path := filepath.Join(dir, name)
	if err := os.WriteFile(path, []byte(content), 0600); err != nil {
		t.Fatalf("write config: %v", err)
	}
	t.Setenv("BURNBOX_CONFIG", path)
	return path
}

func TestLoadDefaultsWhenMissing(t *testing.T) {
	t.Setenv("BURNBOX_CONFIG", filepath.Join(t.TempDir(), "missing.toml"))
	got := Load()
	if got.Mode != "online" || got.RamMB != 512 {
		t.Fatalf("Load() = %+v, want online/512", got)
	}
}

func TestLoadTOML(t *testing.T) {
	writeConfig(t, "config.toml", "# BurnBox defaults\n mode = \"offline\" # stay local\nram_mb = 256\n")
	got := Load()
	if got.Mode != "offline" || got.RamMB != 256 {
		t.Fatalf("Load() = %+v, want offline/256", got)
	}
}

func TestLoadJSON(t *testing.T) {
	writeConfig(t, "config.json", `{"mode":"offline","ram_mb":128}`)
	got := Load()
	if got.Mode != "offline" || got.RamMB != 128 {
		t.Fatalf("Load() = %+v, want offline/128", got)
	}
}

func TestLoadNormalizesBadValues(t *testing.T) {
	writeConfig(t, "config.toml", "mode = \"banana\"\nram_mb = -5\n")
	got := Load()
	if got.Mode != "online" || got.RamMB != 512 {
		t.Fatalf("Load() = %+v, want sanitized online/512", got)
	}
}

// TestLoadPrecedence: $BURNBOX_CONFIG wins over the home config dir, and
// config.toml wins over config.json within it.
func TestLoadPrecedence(t *testing.T) {
	home := t.TempDir()
	t.Setenv("HOME", home)
	dir := filepath.Join(home, ".config", "burnbox")
	if err := os.MkdirAll(dir, 0o755); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "config.toml"), []byte("ram_mb = 111\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	if err := os.WriteFile(filepath.Join(dir, "config.json"), []byte(`{"ram_mb":222}`), 0o600); err != nil {
		t.Fatal(err)
	}

	// Home dir: toml preferred over json.
	if got := Load(); got.RamMB != 111 {
		t.Fatalf("home precedence: got ram_mb %d, want toml's 111", got.RamMB)
	}

	// Explicit override beats both.
	override := filepath.Join(t.TempDir(), "override.toml")
	if err := os.WriteFile(override, []byte("ram_mb = 333\n"), 0o600); err != nil {
		t.Fatal(err)
	}
	t.Setenv("BURNBOX_CONFIG", override)
	if got := Load(); got.RamMB != 333 {
		t.Fatalf("BURNBOX_CONFIG precedence: got ram_mb %d, want 333", got.RamMB)
	}

	// With no override and no toml, json is used.
	t.Setenv("BURNBOX_CONFIG", "")
	if err := os.Remove(filepath.Join(dir, "config.toml")); err != nil {
		t.Fatal(err)
	}
	if got := Load(); got.RamMB != 222 {
		t.Fatalf("json fallback: got ram_mb %d, want 222", got.RamMB)
	}
}

// TestLoadIgnoresMalformedFiles: broken TOML/JSON never fails a run.
func TestLoadIgnoresMalformedFiles(t *testing.T) {
	writeConfig(t, "config.json", `{"mode": not-json`)
	got := Load()
	if got.Mode != "online" || got.RamMB != 512 {
		t.Fatalf("malformed json should fall back to defaults, got %+v", got)
	}
	writeConfig(t, "config.toml", "mode = \"offline\"\nram_mb =\n")
	got = Load()
	if got.Mode != "offline" || got.RamMB != 512 {
		t.Fatalf("partial toml should keep mode and default ram, got %+v", got)
	}
}
