#!/usr/bin/env bash
set -euo pipefail

# No-sudo packaging script for BurnBox
# Expects bin/burnbox and bin/burnbox-core to already exist.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
RELEASE_DIR="$PROJECT_DIR/release"

# Dynamic target architecture (fall back to amd64 on non-Debian hosts)
ARCH=$(dpkg --print-architecture 2>/dev/null || echo "amd64")

# Extract version dynamically from the built binary (single source of truth)
BURNBOX_VERSION=$("$PROJECT_DIR/bin/burnbox" --version | sed 's/BurnBox v//')
if [ -z "$BURNBOX_VERSION" ]; then
    echo "Error: could not determine version from bin/burnbox --version" >&2
    exit 1
fi

# Verify required binaries exist
if [ ! -f "$PROJECT_DIR/bin/burnbox" ]; then
    echo "Error: bin/burnbox not found. Build it first." >&2
    exit 1
fi

if [ ! -f "$PROJECT_DIR/bin/burnbox-core" ]; then
    echo "Error: bin/burnbox-core not found. Build it first." >&2
    exit 1
fi

# Create release directory
rm -rf "$RELEASE_DIR"/* 2>/dev/null || true
mkdir -p "$RELEASE_DIR"

# --- Build .tar.gz archive ---

# Tarball layout:
#   bin/burnbox
#   bin/burnbox-core
#   install.sh
#   packaging/burnbox.desktop
#   packaging/apparmor/burnbox-core
TGZ_PATH="$RELEASE_DIR/burnbox_${BURNBOX_VERSION}_${ARCH}.tar.gz"

mkdir -p "$PROJECT_DIR/tmp_package/bin"
mkdir -p "$PROJECT_DIR/tmp_package/packaging/apparmor"
cp "$PROJECT_DIR/bin/burnbox" "$PROJECT_DIR/tmp_package/bin/"
cp "$PROJECT_DIR/bin/burnbox-core" "$PROJECT_DIR/tmp_package/bin/"
cp "$PROJECT_DIR/scripts/install.sh" "$PROJECT_DIR/tmp_package/"
cp "$PROJECT_DIR/packaging/burnbox.desktop" "$PROJECT_DIR/tmp_package/packaging/"
cp "$PROJECT_DIR/packaging/apparmor/burnbox-core" "$PROJECT_DIR/tmp_package/packaging/apparmor/"

cd "$PROJECT_DIR/tmp_package"
tar czf "$TGZ_PATH" bin/ install.sh packaging/burnbox.desktop packaging/apparmor/burnbox-core
cd "$PROJECT_DIR"
rm -rf "$PROJECT_DIR/tmp_package"

echo "Created: $TGZ_PATH"

# --- Build .deb package ---

# Create package directory structure for dpkg-deb --build
# dpkg-deb --build expects: <dir>/DEBIAN/control, <dir>/usr/local/bin/*, etc.
PKG_BUILD_DIR="$PROJECT_DIR/debian_pkg"
rm -rf "$PKG_BUILD_DIR"
mkdir -p "$PKG_BUILD_DIR/DEBIAN"
mkdir -p "$PKG_BUILD_DIR/usr/local/bin"
mkdir -p "$PKG_BUILD_DIR/usr/local/share/applications"
mkdir -p "$PKG_BUILD_DIR/etc/apparmor.d"

# Copy binaries to the package structure (/usr/local/bin)
cp "$PROJECT_DIR/bin/burnbox" "$PKG_BUILD_DIR/usr/local/bin/"
cp "$PROJECT_DIR/bin/burnbox-core" "$PKG_BUILD_DIR/usr/local/bin/"

# Copy desktop entry to the package structure (/usr/local/share/applications)
cp "$PROJECT_DIR/packaging/burnbox.desktop" "$PKG_BUILD_DIR/usr/local/share/applications/"

# AppArmor profile: Ubuntu 24.04+/26.04 confines unprivileged user namespaces
# by default (kernel.apparmor_restrict_unprivileged_userns=1), which denies the
# sandbox's mounts unless the minimal unconfined userns profile is loaded for
# burnbox-core. Fail loudly if the supported profile was replaced by accident.
APPARMOR_PROFILE_SRC="$PROJECT_DIR/packaging/apparmor/burnbox-core"
if [ ! -f "$APPARMOR_PROFILE_SRC" ] || \
   ! grep -q 'flags=(unconfined)' "$APPARMOR_PROFILE_SRC" || \
   ! grep -q '^[[:space:]]*userns,' "$APPARMOR_PROFILE_SRC"; then
    echo "Error: packaging/apparmor/burnbox-core must be the minimal unconfined userns profile" >&2
    exit 1
fi
cp "$APPARMOR_PROFILE_SRC" "$PKG_BUILD_DIR/etc/apparmor.d/burnbox-core"

# Create DEBIAN/control using dynamically-determined version
cat > "$PKG_BUILD_DIR/DEBIAN/control" <<EOF
Package: burnbox
Version: $BURNBOX_VERSION
Section: utils
Architecture: $ARCH
Priority: optional
Maintainer: BurnBox <burnbox@example.com>
Description: Unprivileged namespace sandbox and RAM wipe engine
Homepage: https://github.com/burnbox/burnbox
EOF

# Create postinst script (no sudo, runs as root during install)
cat > "$PKG_BUILD_DIR/DEBIAN/postinst" <<'POSTINST_EOF'
#!/bin/sh
# postinst: register MIME types and desktop entries (runs as root during .deb install)
set -e

# Update desktop database for system-wide application directory
if [ -x /usr/bin/update-desktop-database ]; then
    update-desktop-database /usr/local/share/applications/ 2>/dev/null || true
fi

# Set MIME types as default for BurnBox if not already set
MIME_TYPES="application/pdf;application/zip;text/html;application/vnd.openxmlformats-officedocument.wordprocessingml.document;x-scheme-handler/http;x-scheme-handler/https;"
if [ -x /usr/bin/xdg-mime ]; then
    xdg-mime default burnbox.desktop "$MIME_TYPES" 2>/dev/null || true
fi

# Load the minimal unconfined userns AppArmor profile shipped at
# /etc/apparmor.d/burnbox-core. On Ubuntu 24.04+/26.04 with
# kernel.apparmor_restrict_unprivileged_userns=1 this profile is what permits
# the sandbox's namespace mounts; without it BurnBox degrades to /dev/shm.
# Enforcing confinement is future work (the shipped profile is unconfined).
APPARMOR_PARSER=""
if [ -x /sbin/apparmor_parser ]; then
    APPARMOR_PARSER=/sbin/apparmor_parser
elif [ -x /usr/sbin/apparmor_parser ]; then
    APPARMOR_PARSER=/usr/sbin/apparmor_parser
elif command -v apparmor_parser >/dev/null 2>&1; then
    APPARMOR_PARSER="$(command -v apparmor_parser)"
fi
if [ -n "$APPARMOR_PARSER" ] && [ -f /etc/apparmor.d/burnbox-core ]; then
    if "$APPARMOR_PARSER" -r /etc/apparmor.d/burnbox-core 2>/dev/null; then
        echo "burnbox: loaded minimal AppArmor profile /etc/apparmor.d/burnbox-core"
    else
        echo "burnbox: could not reload the AppArmor profile; verify manually: sudo apparmor_parser -r /etc/apparmor.d/burnbox-core; sudo aa-status | grep burnbox-core" >&2
    fi
fi

exit 0
POSTINST_EOF

# Create postrm script: unload the minimal AppArmor profile on removal.
cat > "$PKG_BUILD_DIR/DEBIAN/postrm" <<'POSTRM_EOF'
#!/bin/sh
set -e
if [ "$1" = "remove" ] || [ "$1" = "purge" ]; then
    APPARMOR_PARSER=""
    if [ -x /sbin/apparmor_parser ]; then
        APPARMOR_PARSER=/sbin/apparmor_parser
    elif [ -x /usr/sbin/apparmor_parser ]; then
        APPARMOR_PARSER=/usr/sbin/apparmor_parser
    elif command -v apparmor_parser >/dev/null 2>&1; then
        APPARMOR_PARSER="$(command -v apparmor_parser)"
    fi
    if [ -n "$APPARMOR_PARSER" ] && [ -f /etc/apparmor.d/burnbox-core ]; then
        "$APPARMOR_PARSER" -R /etc/apparmor.d/burnbox-core 2>/dev/null || true
    fi
fi
exit 0
POSTRM_EOF

chmod +x "$PKG_BUILD_DIR/DEBIAN/postinst" "$PKG_BUILD_DIR/DEBIAN/postrm"

# Build the .deb package using dynamic version
DEB_PATH="$RELEASE_DIR/burnbox_${BURNBOX_VERSION}_${ARCH}.deb"
dpkg-deb --build "$PKG_BUILD_DIR" "$DEB_PATH"

echo "Created: $DEB_PATH"
echo "Created: $TGZ_PATH"
echo "Packaging complete (version $BURNBOX_VERSION). Outputs in $RELEASE_DIR/"
echo "💡 Recommendation: Run 'burnbox doctor' to verify your host setup is suitable for sandboxing."