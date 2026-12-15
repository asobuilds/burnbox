#!/usr/bin/env bash
set -euo pipefail

# BurnBox full verification: Go build/vet/test, Rust tests + clippy, then the
# end-to-end acceptance run with leak and leftover-process assertions.
#
# Every step's result is recorded so one failure never hides the others; the
# script exits non-zero if anything failed.

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
PROJECT_DIR="$(dirname "$SCRIPT_DIR")"
cd "$PROJECT_DIR"

# Deterministic viewer resolution: an inherited override could point at a
# non-ELF wrapper and change what the tests exercise.
unset BURNBOX_VIEWER

STEP_NAMES=()
STEP_RESULTS=()

TMP_FILES=()
NEW_TMP=""
# make_tmp registers a fresh temp file. It must not be called via $(...):
# the array append would happen in the subshell and never reach cleanup.
make_tmp() {
    NEW_TMP=$(mktemp)
    TMP_FILES+=("$NEW_TMP")
}
cleanup() {
    for file in "${TMP_FILES[@]:-}"; do
        [ -n "$file" ] && rm -f "$file"
    done
    return 0
}
trap cleanup EXIT

run_step() {
    local name="$1"
    shift
    echo ""
    echo "=== $name ==="
    local rc=0
    "$@" || rc=$?
    STEP_NAMES+=("$name")
    if [ "$rc" -eq 0 ]; then
        STEP_RESULTS+=("PASS")
        echo "--- $name: PASS"
    else
        STEP_RESULTS+=("FAIL (rc=$rc)")
        echo "--- $name: FAIL (rc=$rc)"
    fi
}

# Our own invocation patterns (burnbox starts Xephyr with these exact args and
# slirp4netns against the burnbox0 tap); baseline-relative so concurrent
# unrelated servers are never blamed on this run.
snapshot_processes() {
    {
        pgrep -f 'Xephyr .*-screen 1280x800 -ac' 2>/dev/null || true
        pgrep -f 'slirp4netns.*burnbox0' 2>/dev/null || true
    } | sort -n
}

echo "=== Baseline: /dev/shm and helper processes ==="
make_tmp; SHM_BASELINE=$NEW_TMP
ls -d /dev/shm/burnbox-* 2>/dev/null >"$SHM_BASELINE" || true
make_tmp; PROC_BASELINE=$NEW_TMP
snapshot_processes >"$PROC_BASELINE"
echo "burnbox-* workspaces before: $(wc -l <"$SHM_BASELINE")"
echo "helper processes before: $(wc -l <"$PROC_BASELINE")"

run_step "go build ./..." go build ./...
run_step "go vet ./..." go vet ./...
run_step "go test ./..." go test ./...
run_step "rust test + clippy" bash -c 'cd sandbox-core && cargo test --offline && cargo clippy --all-targets -- -D warnings'
run_step "acceptance.sh" ./scripts/acceptance.sh

echo ""
echo "=== Post-run leak checks ==="
make_tmp; SHM_NOW=$NEW_TMP
ls -d /dev/shm/burnbox-* 2>/dev/null >"$SHM_NOW" || true
NEW_SHM=$(comm -13 <(sort "$SHM_BASELINE") <(sort "$SHM_NOW") || true)
if [ -n "$NEW_SHM" ]; then
    STEP_NAMES+=("no new /dev/shm workspaces")
    STEP_RESULTS+=("FAIL")
    echo "❌ new /dev/shm/burnbox-* workspaces remain:"
    echo "$NEW_SHM"
else
    STEP_NAMES+=("no new /dev/shm workspaces")
    STEP_RESULTS+=("PASS")
    echo "✅ no new /dev/shm/burnbox-* workspaces"
fi

# Give teardown a few seconds to finish, then require no new helper process.
make_tmp; PROC_NOW=$NEW_TMP
NEW_PROCS=""
for attempt in $(seq 1 15); do
    snapshot_processes >"$PROC_NOW"
    NEW_PROCS=$(comm -13 <(sort "$PROC_BASELINE") <(sort "$PROC_NOW") || true)
    [ -z "$NEW_PROCS" ] && break
    sleep 1
done
if [ -n "$NEW_PROCS" ]; then
    STEP_NAMES+=("no leftover Xephyr/slirp4netns")
    STEP_RESULTS+=("FAIL")
    echo "❌ helper processes left behind (pids): $NEW_PROCS"
    for pid in $NEW_PROCS; do
        ps -o pid=,args= -p "$pid" 2>/dev/null || true
    done
else
    STEP_NAMES+=("no leftover Xephyr/slirp4netns")
    STEP_RESULTS+=("PASS")
    echo "✅ no leftover Xephyr/slirp4netns"
fi

echo ""
echo "========================================="
echo "test_all.sh Summary"
echo "========================================="
FAILED=0
for i in "${!STEP_NAMES[@]}"; do
    printf '  %-32s %s\n' "${STEP_NAMES[$i]}" "${STEP_RESULTS[$i]}"
    case "${STEP_RESULTS[$i]}" in
        PASS) ;;
        *) FAILED=$((FAILED + 1)) ;;
    esac
done
echo "========================================="
if [ "$FAILED" -eq 0 ]; then
    echo "✅ ALL CHECKS PASSED"
    exit 0
fi
echo "❌ $FAILED CHECK(S) FAILED"
exit 1
