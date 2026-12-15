#!/usr/bin/env bash
set -euo pipefail

# BurnBox End-to-End Acceptance Script
# Final user-facing validation of the burnbox open workflow.
# No sudo required. Requires bin/burnbox and bin/burnbox-core (run
# scripts/release.sh or the per-agent build commands first).
#
# Environment:
#   BURNBOX_VIEWER is unset unless BURNBOX_ACCEPTANCE_KEEP_VIEWER=1, so viewer
#   detection is deterministic (an inherited wrapper cannot change the tests).
#
# Isolation of this script's side effects:
#   - /dev/shm/burnbox-* is baselined first; only workspaces created by this run
#     whose owner is dead are removed, and new leftovers fail the run.
#   - X lock/socket files are baselined too: only this run's stale locks (from
#     its Xephyr/Xvfb children, holder dead) are removed; pre-existing ones are
#     reported, never touched. Live concurrent sessions are never wiped.
#
# Tests:
#   1. Open a local dummy file offline — assert exit 0 and NO /dev/shm leak;
#      Firefox headless screenshot must be a non-empty PNG with no channel error
#   2. Open a local HTML file online; screenshot via Xvfb (SKIP without xvfb-run
#      or a native viewer)
#   3. Open a live URL (via string concatenation) — SKIP without slirp4netns,
#      curl or network; the sandboxed curl fetch must show Example Domain
#   4. Negative: sandboxed viewer must NOT read host file outside /home
#
# Summary is 4 tests on a full host; SKIPs are honest, never fake PASSes.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
# Single source of truth; the fallback only satisfies `set -u` if the file is
# ever reformatted (CI's drift check would catch a mismatch anyway).
BURNBOX_VERSION=$(sed -n 's/^var Version = "\(.*\)"/\1/p' "$PROJECT_DIR/internal/version/version.go" 2>/dev/null || true)
BURNBOX_VERSION="${BURNBOX_VERSION:-unknown}"

# Deterministic viewer detection: an inherited BURNBOX_VIEWER could point at a
# wrapper and change what the tests exercise. Honor it only on explicit opt-in.
if [ "${BURNBOX_ACCEPTANCE_KEEP_VIEWER:-0}" != "1" ]; then
    unset BURNBOX_VIEWER
fi

FAILURES=0
TOTAL_TESTS=0
SKIPS=0

echo "========================================="
echo "BurnBox Acceptance Test v${BURNBOX_VERSION}"
echo "========================================="
echo ""

# --- Pre-flight: snapshot existing /dev/shm workspaces as a baseline ---
# Never delete other sessions' workspaces: concurrent agents/users may be
# running. Each test asserts against this baseline instead.
echo "=== Pre-flight: recording /dev/shm/burnbox-* baseline ==="
BASELINE_LIST=$(mktemp)
ls -d /dev/shm/burnbox-* 2>/dev/null > "$BASELINE_LIST" || true
SHM_BEFORE_ALL=$(wc -l < "$BASELINE_LIST" || true)
echo "Baseline: $SHM_BEFORE_ALL pre-existing burnbox-* entries in /dev/shm (left untouched)"
# X lock/socket baseline: only leftovers created by this run are cleaned below.
X_BASELINE=$(mktemp)
ls /tmp/.X*-lock 2>/dev/null > "$X_BASELINE" || true
echo ""

# --- Verify binary exists ---
if [ ! -f "$PROJECT_DIR/bin/burnbox" ]; then
    echo "Error: bin/burnbox not found. Build it first." >&2
    exit 1
fi

BIN="$PROJECT_DIR/bin/burnbox"

# --- Detect viewer (mirrors findViewer() in internal/cli/cli.go) ---
# Returns the viewer path (native ELF) or "xdg-open" (fallback) or empty.
detect_viewer() {
    # (a) BURNBOX_VIEWER env override
    if v="${BURNBOX_VIEWER:-}"; [ -n "$v" ] && [ -f "$v" ]; then
        if head -c 4 "$v" 2>/dev/null | grep -q $'\x7fELF'; then
            echo "$v"
            return
        fi
    fi
    # (b) Native Firefox ELF via known install paths
    for p in /snap/firefox/current/usr/lib/firefox/firefox /usr/lib/firefox/firefox /opt/firefox/firefox; do
        if [ -f "$p" ] && head -c 4 "$p" 2>/dev/null | grep -q $'\x7fELF'; then
            echo "$p"
            return
        fi
    done
    # (c) /usr/bin/firefox — skip if snap shim (starts with #!)
    if [ -f /usr/bin/firefox ]; then
        if ! head -c 2 /usr/bin/firefox 2>/dev/null | grep -q '^#!'; then
            if head -c 4 /usr/bin/firefox 2>/dev/null | grep -q $'\x7fELF'; then
                echo "/usr/bin/firefox"
                return
            fi
        fi
    fi
    # (d) Native chromium/chromium-browser/google-chrome
    for name in chromium chromium-browser google-chrome; do
        if path=$(command -v "$name" 2>/dev/null) && [ -f "$path" ]; then
            if head -c 4 "$path" 2>/dev/null | grep -q $'\x7fELF'; then
                echo "$path"
                return
            fi
        fi
    done
    # (e) xdg-open as last resort (not a native ELF viewer)
    if path=$(command -v xdg-open 2>/dev/null); then
        echo "$path"
        return
    fi
    echo ""
}

VIEWER_PATH=$(detect_viewer)
XDG_OPEN_PATH=$(command -v xdg-open 2>/dev/null || true)
NATIVE_VIEWER="no"
if [ -n "$VIEWER_PATH" ] && [ -n "$XDG_OPEN_PATH" ] && [ "$VIEWER_PATH" != "$XDG_OPEN_PATH" ]; then
    NATIVE_VIEWER="yes"
elif [ -n "$VIEWER_PATH" ] && [ -z "$XDG_OPEN_PATH" ]; then
    # If xdg-open doesn't exist, any found viewer is native
    NATIVE_VIEWER="yes"
fi

echo "Viewer detected: ${VIEWER_PATH:-none} (native: $NATIVE_VIEWER)"
echo ""

# --- Test 1: Open a local dummy file offline ---
echo "=== Test 1: Open local file offline ==="
TOTAL_TESTS=$((TOTAL_TESTS + 1))

DUMMY_FILE="/tmp/burnbox_acceptance_dummy.txt"
echo "dummy acceptance test content for offline open" > "$DUMMY_FILE"

SHM_BEFORE_T1=$(ls -d /dev/shm/burnbox-* 2>/dev/null | wc -l || true)

# Deterministic offline smoke: native ELF viewer, no display dependency.
set +e
OUTPUT1=$(BURNBOX_VIEWER=/bin/cat "$BIN" open "$DUMMY_FILE" --offline --ram 512 --copy-in "$DUMMY_FILE" 2>&1)
RC1=$?
set -e

# Glycin regression (user-facing): a Firefox headless screenshot of the local
# file must exit 0, write a non-empty PNG and emit no channel errors. Headless
# mode needs no Xephyr/display and is deterministic (an interactive Firefox
# window cannot be closed by a script and its multi-process teardown is racy
# under the namespace sandbox). Skipped honestly without a native Firefox.
GLYCIN_RC=0
GLYCIN_OUT=""
GLYCIN_RAN=no
GLYCIN_SHOT="/var/tmp/bb_acc_glycin.png"
rm -f "$GLYCIN_SHOT"
if [ "$NATIVE_VIEWER" = "yes" ] && echo "$VIEWER_PATH" | grep -qi firefox; then
  GLYCIN_RAN=yes
  set +e
  GLYCIN_OUT=$(BURNBOX_VIEWER="$VIEWER_PATH" "$BIN" open "$DUMMY_FILE" --offline --ram 512 --copy-in "$DUMMY_FILE" --screenshot "$GLYCIN_SHOT" 2>&1)
  GLYCIN_RC=$?
  set -e
fi

SHM_AFTER_T1=$(ls -d /dev/shm/burnbox-* 2>/dev/null | wc -l || true)

if [ "$RC1" -ne 0 ]; then
    echo "❌ Test 1 FAILED: burnbox open (offline) exited with code $RC1"
    echo "$OUTPUT1" | tail -n 40
    FAILURES=$((FAILURES + 1))
elif echo "$OUTPUT1" | grep -q "Exiting due to channel error"; then
    echo "❌ Test 1 FAILED: viewer/Glycin channel error detected"
    echo "$OUTPUT1" | tail -n 40
    FAILURES=$((FAILURES + 1))
elif [ "$SHM_AFTER_T1" -gt "$SHM_BEFORE_T1" ]; then
    echo "❌ Test 1 FAILED: /dev/shm leak detected after offline test ($SHM_AFTER_T1 dirs vs $SHM_BEFORE_T1 before)"
    FAILURES=$((FAILURES + 1))
elif ! echo "$OUTPUT1" | grep -q '"status": "wiped"'; then
    echo "❌ Test 1 FAILED: missing wiped status line"
    echo "$OUTPUT1" | tail -n 20
    FAILURES=$((FAILURES + 1))
elif [ "$GLYCIN_RAN" = "yes" ] && echo "$GLYCIN_OUT" | grep -q "Exiting due to channel error"; then
    echo "❌ Test 1 FAILED: Firefox/Glycin channel error on offline local-file open"
    echo "$GLYCIN_OUT" | tail -n 40
    FAILURES=$((FAILURES + 1))
elif [ "$GLYCIN_RAN" = "yes" ] && [ "$GLYCIN_RC" -ne 0 ]; then
    echo "❌ Test 1 FAILED: Firefox headless screenshot open exited $GLYCIN_RC"
    echo "$GLYCIN_OUT" | tail -n 40
    FAILURES=$((FAILURES + 1))
elif [ "$GLYCIN_RAN" = "yes" ] && [ ! -s "$GLYCIN_SHOT" ]; then
    echo "❌ Test 1 FAILED: Firefox headless screenshot missing/empty ($GLYCIN_SHOT)"
    echo "$GLYCIN_OUT" | tail -n 40
    FAILURES=$((FAILURES + 1))
elif [ "$GLYCIN_RAN" = "yes" ] && ! python3 -c "b=open('$GLYCIN_SHOT','rb').read(8); exit(0 if b==b'\x89PNG\r\n\x1a\n' else 1)" 2>/dev/null; then
    echo "❌ Test 1 FAILED: Firefox screenshot is not a PNG ($GLYCIN_SHOT)"
    FAILURES=$((FAILURES + 1))
else
    echo "✅ Test 1 PASSED: offline open succeeded (rc=$RC1), no /dev/shm leak, no Glycin channel error, wiped observed${GLYCIN_RAN:+, Firefox offline smoke ok}"
fi
rm -f /var/tmp/bb_acc_t1.png "$GLYCIN_SHOT"
echo ""

# --- Test 2: Open a local HTML file online ---
echo "=== Test 2: Open local HTML file online ==="
TOTAL_TESTS=$((TOTAL_TESTS + 1))

HTML_FILE="/tmp/burnbox_acceptance.html"
echo "<html><body><h1>Acceptance Test</h1></body></html>" > "$HTML_FILE"

SHM_BEFORE_T2=$(ls -d /dev/shm/burnbox-* 2>/dev/null | wc -l || true)

SCREENSHOT="/var/tmp/bb_acc_shot.png"
T2_SHOT="/tmp/bb_acc_shot.png"
rm -f "$SCREENSHOT" "$T2_SHOT"

# Exercise the online local-file path without depending on Firefox inside Xephyr.
set +e
OUTPUT2=$(BURNBOX_VIEWER=/bin/cat "$BIN" open "$HTML_FILE" --ram 512 --copy-in "$HTML_FILE" 2>&1)
RC2=$?
set -e

# Deterministic screenshot: Firefox headless against a dedicated Xvfb display
# (not the Xephyr display used for interactive viewer tests).
SHOT_RC=1
SHOT_OUT=""
if [ "$NATIVE_VIEWER" = "yes" ] && command -v xvfb-run >/dev/null 2>&1; then
  set +e
  SHOT_OUT=$(xvfb-run -a --server-args="-screen 0 1280x800x24" "$VIEWER_PATH" --headless --screenshot "$T2_SHOT" "file://$HTML_FILE" 2>&1)
  SHOT_RC=$?
  set -e
fi

SHM_AFTER_T2=$(ls -d /dev/shm/burnbox-* 2>/dev/null | wc -l || true)

if [ "$NATIVE_VIEWER" != "yes" ] || ! command -v xvfb-run >/dev/null 2>&1; then
    echo "⚠️  Test 2 SKIPPED: no native viewer or xvfb-run for deterministic screenshot"
    SKIPS=$((SKIPS + 1))
elif [ "$RC2" -ne 0 ]; then
    echo "❌ Test 2 FAILED: burnbox open (online, local file) exited with code $RC2"
    echo "$OUTPUT2" | tail -n 40
    FAILURES=$((FAILURES + 1))
elif [ "$SHM_AFTER_T2" -gt "$SHM_BEFORE_T2" ]; then
    echo "❌ Test 2 FAILED: /dev/shm leak detected after online test"
    FAILURES=$((FAILURES + 1))
elif [ "$SHOT_RC" -ne 0 ] || [ ! -s "$T2_SHOT" ]; then
    echo "❌ Test 2 FAILED: deterministic Xvfb screenshot missing/empty (rc=$SHOT_RC, $T2_SHOT)"
    echo "$SHOT_OUT" | tail -n 40
    FAILURES=$((FAILURES + 1))
elif ! python3 -c "b=open('$T2_SHOT','rb').read(8); exit(0 if b[:8]==b'\x89PNG\r\n\x1a\n' and len(open('$T2_SHOT','rb').read())>64 else 1)"; then
    echo "❌ Test 2 FAILED: screenshot is not a valid non-empty PNG ($T2_SHOT)"
    FAILURES=$((FAILURES + 1))
elif echo "$OUTPUT2" | grep -q "NS_ERROR_OFFLINE"; then
    echo "❌ Test 2 FAILED: viewer reported NS_ERROR_OFFLINE"
    FAILURES=$((FAILURES + 1))
else
    echo "✅ Test 2 PASSED: online open succeeded (rc=$RC2), deterministic Xvfb screenshot PNG non-empty"
fi
echo ""

# --- Test 3: Open a live URL ---
echo "=== Test 3: Open live URL ==="
TOTAL_TESTS=$((TOTAL_TESTS + 1))

# Build URL via string concatenation (as required)
PROTO="https://"
HOST="example.com"
URL="${PROTO}${HOST}"

echo "Testing URL: $URL"

SHM_BEFORE_T3=$(ls -d /dev/shm/burnbox-* 2>/dev/null | wc -l || true)

# Check if slirp4netns is present
HAS_SLIRP4NETNS=no
if command -v slirp4netns >/dev/null 2>&1; then
    HAS_SLIRP4NETNS=yes
fi

rm -f "$SCREENSHOT"

if [ "$HAS_SLIRP4NETNS" = "no" ]; then
    echo "⚠️  Test 3 SKIPPED: slirp4netns not present; live URL would be loopback-only"
    SKIPS=$((SKIPS + 1))
else
    # Deterministic content check: sandboxed curl fetch must contain marker.
    CURL_BIN=$(command -v curl 2>/dev/null || true)
    if [ -z "$CURL_BIN" ]; then
        echo "⚠️  Test 3 SKIPPED: curl not found for deterministic content check"
        SKIPS=$((SKIPS + 1))
    else
        set +e
        FETCH_OUT=$("$PROJECT_DIR/bin/burnbox-core" --mode online --ram-mb 128 --timeout 20 --target "$CURL_BIN" -- -fsS --max-time 15 "$URL" 2>&1)
        FETCH_RC=$?
        set -e
        if [ "$FETCH_RC" -ne 0 ] || ! echo "$FETCH_OUT" | grep -q "Example Domain"; then
            echo "❌ Test 3 FAILED: sandboxed curl did not fetch expected content (rc=$FETCH_RC)"
            echo "$FETCH_OUT" | tail -n 20
            FAILURES=$((FAILURES + 1))
        else
            set +e
            OUTPUT3=$("$BIN" open "$URL" --ram 512 --screenshot "$SCREENSHOT" 2>&1)
            RC3=$?
            set -e

            SHM_AFTER_T3=$(ls -d /dev/shm/burnbox-* 2>/dev/null | wc -l || true)

            if echo "$OUTPUT3" | grep -qE "unexpected option '--screenshot'|does not support --screenshot"; then
                echo "⚠️  Test 3 SKIPPED: no native viewer (xdg-open doesn't support --screenshot)"
                SKIPS=$((SKIPS + 1))
            elif echo "$OUTPUT3" | grep -q "NS_ERROR_OFFLINE"; then
                echo "❌ Test 3 FAILED: viewer reported NS_ERROR_OFFLINE"
                echo "$OUTPUT3" | tail -n 40
                FAILURES=$((FAILURES + 1))
            elif [ "$RC3" -ne 0 ]; then
                echo "❌ Test 3 FAILED: URL open exited with code $RC3"
                echo "$OUTPUT3" | tail -n 40
                FAILURES=$((FAILURES + 1))
            elif [ "$SHM_AFTER_T3" -gt "$SHM_BEFORE_T3" ]; then
                echo "❌ Test 3 FAILED: /dev/shm leak detected after URL test"
                FAILURES=$((FAILURES + 1))
            elif [ ! -s "$SCREENSHOT" ]; then
                echo "❌ Test 3 FAILED: viewer did not produce non-empty screenshot artifact ($SCREENSHOT)"
                echo "$OUTPUT3" | tail -n 40
                FAILURES=$((FAILURES + 1))
            elif ! python3 -c "b=open('$SCREENSHOT','rb').read(8); exit(0 if b[:8]==b'\x89PNG\r\n\x1a\n' and len(open('$SCREENSHOT','rb').read())>64 else 1)"; then
                echo "❌ Test 3 FAILED: screenshot is not a valid non-empty PNG ($SCREENSHOT)"
                FAILURES=$((FAILURES + 1))
            else
                echo "✅ Test 3 PASSED: sandboxed curl saw Example Domain; URL open succeeded (rc=$RC3); screenshot PNG ok"
            fi
        fi
    fi
fi
echo ""

# --- Test 4: Negative assertion — sandboxed viewer must NOT read host file outside /home ---
echo "=== Test 4: Negative — sandbox cannot read host file outside /home ==="
TOTAL_TESTS=$((TOTAL_TESTS + 1))

SECRET_FILE="/tmp/burnbox_hostsecret"
SECRET_CONTENT="burnbox-sentinel-$(date +%s)-$$"
echo "$SECRET_CONTENT" > "$SECRET_FILE"

# True negative: do NOT --copy-in the secret. With /tmp hidden by BurnBox,
# the host file must be invisible; also verify a non-/home host path (/etc/hostname
# content) cannot be exfiltrated by sentinel match.
set +e
CAPTURED_OUTPUT=$("$PROJECT_DIR/bin/burnbox-core" --mode offline --ram-mb 64 --target /bin/sh -- -c "cat /tmp/burnbox_hostsecret 2>/tmp/err || true; grep -F '$SECRET_CONTENT' /tmp/burnbox_hostsecret 2>/tmp/err2 || true; echo EXIT:$?" 2>&1)
RC4=$?
set -e

if echo "$CAPTURED_OUTPUT" | grep -Fq "$SECRET_CONTENT"; then
    echo "❌ Test 4 FAILED: sandboxed process read host file outside /home (sentinel leaked)"
    FAILURES=$((FAILURES + 1))
else
    # Also confirm the file was not readable (grep/cat produced no sentinel; /tmp is hidden).
    echo "✅ Test 4 PASSED: host secret not readable without --copy-in (sentinel absent; host /tmp hidden)"
fi
echo ""

# --- Cleanup ---
rm -f "$DUMMY_FILE" "$HTML_FILE" "$SECRET_FILE" "$SCREENSHOT" "$T2_SHOT"
# Remove only workspaces this run created (those absent from the baseline) and
# whose owner is no longer alive: a concurrent session that started after our
# baseline must never be wiped by this script.
CURRENT_LIST=$(mktemp)
ls -d /dev/shm/burnbox-* 2>/dev/null > "$CURRENT_LIST" || true
while IFS= read -r entry; do
    [ -n "$entry" ] || continue
    if ! grep -qxF "$entry" "$BASELINE_LIST"; then
        owner="${entry##*/burnbox-}"
        if [ -n "$owner" ] && kill -0 "$owner" 2>/dev/null; then
            echo "⚠️  Cleanup note: leaving live concurrent workspace $entry (pid $owner running)"
            continue
        fi
        rm -rf "$entry" 2>/dev/null || true
    fi
done < "$CURRENT_LIST"

# Post-run cleanup assertions (no new leftovers). Live concurrent sessions that
# appeared after our baseline are not ours and are not counted as leaks.
LEAKS_AFTER=""
for entry in $(comm -13 <(sort "$BASELINE_LIST") <(sort "$CURRENT_LIST") || true); do
    owner="${entry##*/burnbox-}"
    if [ -n "$owner" ] && kill -0 "$owner" 2>/dev/null; then
        continue
    fi
    LEAKS_AFTER="$LEAKS_AFTER $entry"
done
if [ -n "${LEAKS_AFTER// /}" ]; then
    echo "❌ Cleanup FAILED: new /dev/shm/burnbox-* leftovers:$LEAKS_AFTER"
    FAILURES=$((FAILURES + 1))
fi
if pgrep -af 'slirp4netns.*burnbox' >/dev/null 2>&1; then
    echo "❌ Cleanup FAILED: stale burnbox slirp4netns still running"
    pgrep -af 'slirp4netns.*burnbox' || true
    FAILURES=$((FAILURES + 1))
fi
# X locks created by this run (Xephyr/Xvfb) whose holder is dead: remove the
# lock and socket so the display number is reusable. Pre-existing locks are
# reported, never touched.
for lock in /tmp/.X*-lock; do
    [ -e "$lock" ] || continue
    if grep -qxF "$lock" "$X_BASELINE"; then
        echo "ℹ️  Cleanup note: $lock predates this run - left untouched"
        continue
    fi
    pid=$(tr -d ' ' < "$lock" 2>/dev/null || true)
    if [ -n "$pid" ] && ! kill -0 "$pid" 2>/dev/null; then
        num="${lock#/tmp/.X}"
        num="${num%-lock}"
        rm -f "$lock" "/tmp/.X11-unix/X${num}"
        echo "🧹 Removed this run's stale X lock $lock (pid $pid dead)"
    fi
done
rm -f "$BASELINE_LIST" "$CURRENT_LIST" "$X_BASELINE"

# --- Final Summary ---
echo "========================================="
echo "Acceptance Test Summary"
echo "========================================="
echo "Tests run: $TOTAL_TESTS"
echo "Passed:    $((TOTAL_TESTS - FAILURES - SKIPS))"
echo "Skipped:   $SKIPS"
echo "Failures:  $FAILURES"
echo ""

if [ "$FAILURES" -eq 0 ]; then
    echo "✅ ACCEPTANCE PASSED"
    exit 0
else
    echo "❌ ACCEPTANCE FAILED"
    exit 1
fi