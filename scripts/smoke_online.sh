#!/usr/bin/env bash
set -euo pipefail

# BurnBox online smoke: prove the sandbox gets real network access through
# slirp4netns and leaves no RAM workspace behind.
#
# Honest SKIP (never a false PASS) when slirp4netns is missing, curl is
# missing, or the host itself has no connectivity.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
CORE="$PROJECT_DIR/bin/burnbox-core"
URL="https://example.com"

skip() {
    echo "⚠️  SKIP: $*"
    exit 0
}

[ -x "$CORE" ] || { echo "❌ FAIL: $CORE not found; build sandbox-core first" >&2; exit 1; }
command -v slirp4netns >/dev/null 2>&1 || skip "slirp4netns not on PATH; online fetch would be loopback-only"
command -v curl >/dev/null 2>&1 || skip "curl not on PATH"

# The sandbox can only reach the network if the host can.
if ! curl -sS -m 5 -o /dev/null "$URL" 2>/dev/null; then
    skip "host has no connectivity to $URL"
fi

echo "=== Baseline: /dev/shm/burnbox-* ==="
SHM_BASELINE=$(mktemp)
trap 'rm -f "$SHM_BASELINE"' EXIT
ls -d /dev/shm/burnbox-* 2>/dev/null >"$SHM_BASELINE" || true
echo "pre-existing entries: $(wc -l <"$SHM_BASELINE")"

echo "=== Running online fetch inside the sandbox ==="
set +e
OUTPUT=$("$CORE" --mode online --ram-mb 128 \
    --target /usr/bin/curl -- \
    -sS -m 10 "$URL" -o /dev/null -w 'HTTP %{http_code}\n' 2>&1)
RC=$?
set -e
echo "$OUTPUT"
echo "burnbox-core exit: $RC"

FAILED=0
if [ "$RC" -ne 0 ]; then
    echo "❌ FAIL: burnbox-core exited $RC"
    FAILED=1
fi
if ! grep -q 'HTTP 200' <<<"$OUTPUT"; then
    echo "❌ FAIL: expected 'HTTP 200' in output"
    FAILED=1
fi
if ! grep -q 'slirp4netns ready' <<<"$OUTPUT"; then
    # slirp4netns may be present but unable to configure the tap on a
    # restricted host: that is a capability SKIP, not a silent pass.
    if grep -qE 'did not become ready|could not start slirp4netns|cannot bring loopback up' <<<"$OUTPUT"; then
        skip "slirp4netns could not configure the sandbox network on this host"
    fi
    echo "❌ FAIL: expected 'slirp4netns ready' in output"
    FAILED=1
fi

SHM_NOW=$(mktemp)
ls -d /dev/shm/burnbox-* 2>/dev/null >"$SHM_NOW" || true
NEW_SHM=$(comm -13 <(sort "$SHM_BASELINE") <(sort "$SHM_NOW") || true)
rm -f "$SHM_NOW"
if [ -n "$NEW_SHM" ]; then
    echo "❌ FAIL: /dev/shm/burnbox-* workspace left behind:"
    echo "$NEW_SHM"
    FAILED=1
fi

if [ "$FAILED" -eq 0 ]; then
    echo "✅ ONLINE SMOKE PASSED: HTTP 200 via slirp4netns, no workspace leak"
    exit 0
fi
echo "❌ ONLINE SMOKE FAILED"
exit 1
