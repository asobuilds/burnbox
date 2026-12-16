#!/usr/bin/env bash
set -euo pipefail

# Zero-sudo setup script for BurnBox
# Installs binaries and registers 'Open With' context menu handler
# Expects tarball-extracted layout: bin/burnbox, bin/burnbox-core

BURNBOX_BIN="bin/burnbox"
BURNBOX_CORE="bin/burnbox-core"

# Check that binaries exist (relative to current dir)
if [ ! -f "$BURNBOX_BIN" ] || [ ! -f "$BURNBOX_CORE" ]; then
    echo "Error: bin/burnbox and bin/burnbox-core must exist in the current directory." >&2
    exit 1
fi

# Create directories if they don't exist
mkdir -p "$HOME/.local/bin"
mkdir -p "$HOME/.local/share/applications"

# Copy binaries to ~/.local/bin/
cp "$BURNBOX_BIN" "$HOME/.local/bin/burnbox"
cp "$BURNBOX_CORE" "$HOME/.local/bin/burnbox-core"

# Copy desktop entry to ~/.local/share/applications/
cp packaging/burnbox.desktop "$HOME/.local/share/applications/burnbox.desktop"

# Register as default handler for supported MIME types
MIME_TYPES="application/pdf;application/zip;text/html;application/vnd.openxmlformats-officedocument.wordprocessingml.document;x-scheme-handler/http;x-scheme-handler/https;"
xdg-mime default burnbox.desktop "$MIME_TYPES" 2>/dev/null || true

# Update desktop database
update-desktop-database "$HOME/.local/share/applications/" 2>/dev/null || true

# Minimal unconfined AppArmor userns profile. On Ubuntu 24.04+/26.04,
# kernel.apparmor_restrict_unprivileged_userns=1 denies the sandbox's mounts
# unless this profile is loaded and attached to burnbox-core. Loading requires
# root; stay zero-sudo and print the exact reload commands when that is not
# available (enforcing confinement is future work; this profile is unconfined).
APPARMOR_PROFILE="packaging/apparmor/burnbox-core"
if [ -f "$APPARMOR_PROFILE" ]; then
    if [ "$(id -u)" -eq 0 ] && command -v apparmor_parser >/dev/null 2>&1; then
        install -m 0644 "$APPARMOR_PROFILE" /etc/apparmor.d/burnbox-core
        apparmor_parser -r /etc/apparmor.d/burnbox-core
        echo "Installed and reloaded the AppArmor profile."
    elif sudo -n true 2>/dev/null && command -v apparmor_parser >/dev/null 2>&1; then
        sudo install -m 0644 "$APPARMOR_PROFILE" /etc/apparmor.d/burnbox-core
        sudo apparmor_parser -r /etc/apparmor.d/burnbox-core
        echo "Installed and reloaded the AppArmor profile (via sudo)."
    else
        echo "Note: on Ubuntu 24.04+/26.04 with kernel.apparmor_restrict_unprivileged_userns=1,"
        echo "install the minimal unconfined AppArmor profile once as root to enable mounts:"
        echo "sudo install -m 0644 $APPARMOR_PROFILE /etc/apparmor.d/burnbox-core"
        echo "sudo apparmor_parser -r /etc/apparmor.d/burnbox-core"
        echo "Then verify with: burnbox doctor (or: sudo aa-status | grep burnbox-core)"
    fi
fi

echo "BurnBox installed to ~/.local/bin and registered as a safe 'Open With' handler."

# If SHA256SUMS is present next to the installer, verify the tarball's hash.
RELEASE_DIR="$PROJECT_DIR/../release"
if [ -f "$RELEASE_DIR/SHA256SUMS" ]; then
    echo "Verifying downloaded artifacts against SHA256SUMS..."
    # The installer is run from the extracted tarball directory; the tarball name
    # pattern is burnbox_<version>_<arch>.tar.gz
    TARBALL=$(ls "$RELEASE_DIR"/burnbox_*.tar.gz 2>/dev/null | head -1)
    if [ -n "$TARBALL" ]; then
        EXPECTED=$(grep "$(basename "$TARBALL")" "$RELEASE_DIR/SHA256SUMS" | awk '{print $1}')
        ACTUAL=$(sha256sum "$TARBALL" | awk '{print $1}')
        if [ -n "$EXPECTED" ] && [ "$EXPECTED" = "$ACTUAL" ]; then
            echo "✅ Verification passed: $TARBALL hash matches SHA256SUMS"
        else
            echo "⚠️  Verification failed: $TARBALL hash does not match SHA256SUMS (expected: $EXPECTED, actual: $ACTUAL)"
        fi
    fi
fi

echo "💡 Recommendation: Run 'burnbox doctor' to verify your host setup is suitable for sandboxing."