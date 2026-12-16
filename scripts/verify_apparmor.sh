#!/usr/bin/env bash
set -euo pipefail

# Verify the minimal unconfined userns AppArmor profile that Ubuntu 24.04+/26.04
# needs when kernel.apparmor_restrict_unprivileged_userns=1. The shipped
# packaging/apparmor/burnbox-core profile is the supported configuration;
# enforcing confinement is future work.
#
# Non-root: checks that the installed profile exists and matches the source,
# and prints the exact reload commands. Root: installs/reloads the profile and
# verifies it is present in the loaded AppArmor profile set.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"
SOURCE_PROFILE="$PROJECT_DIR/packaging/apparmor/burnbox-core"
INSTALLED_PROFILE="/etc/apparmor.d/burnbox-core"
PROFILES_FILE="/sys/kernel/security/apparmor/profiles"
RESTRICT_FILE="/proc/sys/kernel/apparmor_restrict_unprivileged_userns"

print_reload_commands() {
    echo "sudo install -m 0644 packaging/apparmor/burnbox-core /etc/apparmor.d/burnbox-core"
    echo "sudo apparmor_parser -r /etc/apparmor.d/burnbox-core"
}

find_parser() {
    if [ -x /sbin/apparmor_parser ]; then
        echo /sbin/apparmor_parser
    elif [ -x /usr/sbin/apparmor_parser ]; then
        echo /usr/sbin/apparmor_parser
    elif command -v apparmor_parser >/dev/null 2>&1; then
        command -v apparmor_parser
    fi
}

# loaded_state prints loaded, not-loaded or unknown. Reading the securityfs
# profile set can fail with EACCES even when the file mode looks readable, so
# actually cat it and fall back to aa-status.
loaded_state() {
    local content out
    if content="$(cat "$PROFILES_FILE" 2>/dev/null)"; then
        if printf '%s\n' "$content" | grep -q '^burnbox-core'; then
            echo loaded
        else
            echo not-loaded
        fi
        return
    fi
    if command -v aa-status >/dev/null 2>&1; then
        out="$(aa-status 2>&1 || true)"
        if printf '%s\n' "$out" | grep -q 'burnbox-core'; then
            echo loaded
        elif printf '%s\n' "$out" | grep -qi 'enough privilege\|permission denied'; then
            echo unknown
        elif printf '%s\n' "$out" | grep -qi 'apparmor module is loaded'; then
            echo not-loaded
        else
            echo unknown
        fi
        return
    fi
    echo unknown
}

echo "BurnBox AppArmor profile verification"
echo "====================================="
if [ -r "$RESTRICT_FILE" ]; then
    echo "kernel.apparmor_restrict_unprivileged_userns=$(cat "$RESTRICT_FILE")"
else
    echo "kernel.apparmor_restrict_unprivileged_userns=unknown"
fi

if [ ! -f "$SOURCE_PROFILE" ]; then
    echo "FAIL: source profile not found: $SOURCE_PROFILE" >&2
    echo "Reload commands:"
    print_reload_commands
    exit 1
fi
if ! grep -q 'flags=(unconfined)' "$SOURCE_PROFILE" || \
   ! grep -q '^[[:space:]]*userns,' "$SOURCE_PROFILE"; then
    echo "FAIL: $SOURCE_PROFILE is not the minimal unconfined userns profile" >&2
    exit 1
fi
echo "Source profile: $SOURCE_PROFILE (minimal unconfined userns)"
echo "Reload commands:"
print_reload_commands

if [ "$(id -u)" -eq 0 ]; then
    if [ ! -f "$INSTALLED_PROFILE" ] || ! cmp -s "$SOURCE_PROFILE" "$INSTALLED_PROFILE"; then
        install -m 0644 "$SOURCE_PROFILE" "$INSTALLED_PROFILE"
        echo "Installed minimal profile to $INSTALLED_PROFILE"
    else
        echo "Installed profile: $INSTALLED_PROFILE matches source"
    fi
    PARSER="$(find_parser)"
    if [ -z "$PARSER" ]; then
        echo "FAIL: apparmor_parser not found; cannot reload $INSTALLED_PROFILE" >&2
        exit 1
    fi
    if ! "$PARSER" -r "$INSTALLED_PROFILE"; then
        echo "FAIL: apparmor_parser could not reload $INSTALLED_PROFILE" >&2
        exit 1
    fi
    echo "Reloaded $INSTALLED_PROFILE with $PARSER"
    if [ "$(loaded_state)" != "loaded" ]; then
        echo "FAIL: burnbox-core profile not found in the loaded AppArmor profile set" >&2
        exit 1
    fi
    echo "PASS: minimal AppArmor profile is installed and loaded"
    exit 0
fi

if [ ! -f "$INSTALLED_PROFILE" ]; then
    echo "FAIL: installed profile not found: $INSTALLED_PROFILE" >&2
    exit 1
fi
if ! cmp -s "$SOURCE_PROFILE" "$INSTALLED_PROFILE"; then
    echo "FAIL: $INSTALLED_PROFILE differs from $SOURCE_PROFILE" >&2
    exit 1
fi
echo "Installed profile: $INSTALLED_PROFILE matches source"

# Try to inspect the loaded profile set; Ubuntu restricts this to root.
LOADED_STATE="$(loaded_state)"
if [ "$LOADED_STATE" = "not-loaded" ]; then
    echo "FAIL: profile file exists but burnbox-core is not in the loaded profile set" >&2
    exit 1
elif [ "$LOADED_STATE" = "loaded" ]; then
    echo "PASS: minimal AppArmor profile is installed and loaded"
    exit 0
fi

echo "PASS: installed profile file exists and matches the minimal profile"
echo "Cannot verify the loaded/attached profile set without root; verify manually:"
echo "  sudo aa-status | grep burnbox-core"
echo "  sudo dmesg | grep -i apparmor | tail"
echo "Or re-run this script as root to reload and verify: sudo ./scripts/verify_apparmor.sh"
exit 0
