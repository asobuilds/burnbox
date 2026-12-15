#!/usr/bin/env bash
set -euo pipefail

# BurnBox X11 smoke: a sandboxed viewer must reach a real Xephyr display via
# the filesystem socket, and the script must clean up only its own Xephyr.
#
# Honest SKIP (never a false PASS) when Xephyr or xdpyinfo is absent.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
CORE="$PROJECT_DIR/bin/burnbox-core"

skip() {
    echo "⚠️  SKIP: $*"
    exit 0
}

find_on_path() {
    command -v "$1" 2>/dev/null || true
}

XEPHYR=$(find_on_path Xephyr)
XDPYINFO=$(find_on_path xdpyinfo)
[ -n "$XEPHYR" ] || skip "Xephyr not on PATH"
[ -n "$XDPYINFO" ] || skip "xdpyinfo not on PATH"
[ -x "$CORE" ] || { echo "❌ FAIL: $CORE not found; build sandbox-core first" >&2; exit 1; }

# Pick a display in :90-:110 with no lock, no socket, and no abstract holder.
display_held() {
    local num="$1"
    # Abstract-namespace X11 socket: bind probe, EADDRINUSE means held.
    python3 - "$num" <<'PY' 2>/dev/null && return 0 || return 1
import socket, sys
num = int(sys.argv[1])
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
try:
    s.bind("\0/tmp/.X11-unix/X%d" % num)
except OSError:
    sys.exit(0)  # held
sys.exit(1)      # free
PY
}

NUM=""
for n in $(seq 90 110); do
    if [ ! -e "/tmp/.X${n}-lock" ] && [ ! -e "/tmp/.X11-unix/X${n}" ] && ! display_held "$n"; then
        NUM="$n"
        break
    fi
done
[ -n "$NUM" ] || skip "no free display in :90-:110"

DISPLAY_NUM=":${NUM}"
SOCKET="/tmp/.X11-unix/X${NUM}"
LOCK="/tmp/.X${NUM}-lock"

XEPHYR_PID=""
cleanup() {
    # Kill only this script's Xephyr, and remove its lock/socket only when the
    # lock still names our PID (never a concurrent server's).
    if [ -n "$XEPHYR_PID" ] && kill -0 "$XEPHYR_PID" 2>/dev/null; then
        kill "$XEPHYR_PID" 2>/dev/null || true
        wait "$XEPHYR_PID" 2>/dev/null || true
    fi
    if [ -f "$LOCK" ] && [ "$(tr -d ' ' <"$LOCK" 2>/dev/null)" = "$XEPHYR_PID" ]; then
        rm -f "$LOCK" "$SOCKET"
    fi
}
trap cleanup EXIT INT TERM

echo "=== Starting Xephyr on ${DISPLAY_NUM} ==="
"$XEPHYR" "$DISPLAY_NUM" -screen 1280x800 -ac >/dev/null 2>&1 &
XEPHYR_PID=$!

# Wait until the socket exists and accepts connections (server is listening).
WAITED=0
until python3 - "$SOCKET" <<'PY' 2>/dev/null
import socket, sys
s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
s.settimeout(0.2)
try:
    s.connect(sys.argv[1])
except OSError:
    sys.exit(1)
PY
do
    if ! kill -0 "$XEPHYR_PID" 2>/dev/null; then
        skip "Xephyr exited before opening ${SOCKET} (no host display?)"
    fi
    if [ "$WAITED" -ge 50 ]; then
        echo "❌ FAIL: Xephyr did not open ${SOCKET} within 5s"
        exit 1
    fi
    sleep 0.1
    WAITED=$((WAITED + 1))
done
echo "Xephyr ready (pid $XEPHYR_PID)"

echo "=== Running xdpyinfo inside the sandbox ==="
set +e
OUTPUT=$("$CORE" --mode offline --ram-mb 64 \
    --target /bin/sh -- -c "DISPLAY=${DISPLAY_NUM} ${XDPYINFO} | head -5" 2>&1)
RC=$?
set -e
echo "$OUTPUT"
echo "burnbox-core exit: $RC"

if [ "$RC" -ne 0 ] || ! grep -qE 'name of display|version number|vendor string' <<<"$OUTPUT"; then
    if grep -q 'bind-mount denied by host policy' <<<"$OUTPUT"; then
        skip "host policy denies the /tmp/.X11-unix bind mount"
    fi
    echo "❌ FAIL: xdpyinfo could not open ${DISPLAY_NUM} from the sandbox"
    exit 1
fi
if grep -q 'unable to open display' <<<"$OUTPUT"; then
    echo "❌ FAIL: display was not reachable from the sandbox"
    exit 1
fi

echo "✅ X11 SMOKE PASSED: xdpyinfo reached ${DISPLAY_NUM} from the sandbox"
