#!/usr/bin/env bash
# Canonical verification for the optional `hang_detection` watchdog.
#
# Checks, in order:
#   1. the new feature compiles and its unit + end-to-end tests pass;
#   2. all three hang forms are reported with TIDs and blocking functions,
#      within 5 seconds and repeatedly;
#   3. the classic parking_lot cycle reproduces three separate times;
#   4. `hang_detection` coexists with the urgent `send_guard` feature;
#   5. the legacy `deadlock_detection` feature still builds and passes;
#   6. the detector-enabled release binary stays under the 2.2 MB cap;
#   7. the release build still resolves blocking function names.
#
# The script is idempotent and safe to re-run (incremental Cargo builds).
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cd "$REPO_ROOT"

export CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
export RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"

if ! cargo --version >/dev/null 2>&1; then
    for toolchain_bin in "$HOME"/.rustup/toolchains/1.96.0-*/bin "$HOME"/.rustup/toolchains/*/bin; do
        if [ -x "$toolchain_bin/cargo" ] && "$toolchain_bin/cargo" --version >/dev/null 2>&1; then
            export PATH="$toolchain_bin:$PATH"
            break
        fi
    done
fi
if ! cargo --version >/dev/null 2>&1; then
    echo "ERROR: cargo is required but was not found on PATH" >&2
    exit 3
fi

echo "== cargo =="
cargo --version
rustc --version 2>/dev/null || true

LOG_DIR="${TMPDIR:-/tmp}/hang-detection-verify"
mkdir -p "$LOG_DIR"

echo "== 1. unit and end-to-end tests (--features hang_detection) =="
cargo test --features hang_detection --lib hang:: 2>&1 | tee "$LOG_DIR/lib-tests.log"
cargo test --features hang_detection --test hang_detection -- --nocapture 2>&1 \
    | tee "$LOG_DIR/integration-tests.log"

echo "== 2. run the three forms directly for visible evidence =="
cargo build --features hang_detection --bin hang_watch_demo 2>&1 | tee "$LOG_DIR/build-debug.log"
DEMO_BIN="$REPO_ROOT/target/debug/hang_watch_demo"

run_scenario() {
    local scenario="$1"
    local observe="${2:-4}"
    local log="$LOG_DIR/demo-${scenario}.log"
    echo "-- scenario: $scenario"
    "$DEMO_BIN" "$scenario" "$observe" 2>&1 | tee "$log"
    if ! grep -q "HANG_DEMO_RESULT scenario=${scenario} status=PASS" "$log"; then
        echo "ERROR: scenario $scenario did not report PASS" >&2
        return 1
    fi
    local latency reports
    latency="$(grep -o 'first_report_ms=[0-9]*' "$log" | head -1 | cut -d= -f2)"
    reports="$(grep -o 'reports=[0-9]*' "$log" | head -1 | cut -d= -f2)"
    echo "   $scenario: first_report_ms=${latency} reports=${reports}"
    if [ "${latency:-99999}" -gt 5000 ]; then
        echo "ERROR: $scenario first report latency ${latency}ms exceeds 5000ms" >&2
        return 1
    fi
    if [ "${reports:-0}" -lt 2 ]; then
        echo "ERROR: $scenario reported only ${reports} times (need repeated reports)" >&2
        return 1
    fi
}

run_scenario parking-cycle 4
run_scenario mixed-std 4
run_scenario timed-30s 4

echo "== 3. classic cycle reproduced three separate times =="
for reproduction in 1 2 3; do
    run_scenario parking-cycle 3 >/dev/null
    echo "   reproduction $reproduction PASS"
done

echo "== 4. coexistence with send_guard =="
cargo test --features hang_detection,send_guard --lib test_send_guards -- --nocapture 2>&1 \
    | tee "$LOG_DIR/send-guard.log"
cargo check --features hang_detection,send_guard 2>&1 | tee "$LOG_DIR/send-guard-check.log"

echo "== 5. legacy deadlock_detection remains healthy =="
cargo test --features deadlock_detection --lib deadlock:: 2>&1 | tee "$LOG_DIR/deadlock-tests.log"

echo "== 6. release binary size gate (<= 2.2 MB, symbols retained) =="
cargo build --release --features hang_detection --bin hang_watch_demo \
    2>&1 | tee "$LOG_DIR/build-release.log"
SIZE_BYTES="$(stat -c%s "$REPO_ROOT/target/release/hang_watch_demo")"
SIZE_MIB="$(awk -v bytes="$SIZE_BYTES" 'BEGIN { printf "%.2f", bytes / 1048576 }')"
echo "hang_watch_demo release size: ${SIZE_BYTES} bytes (${SIZE_MIB} MiB)"
if [ "$SIZE_BYTES" -gt 2200000 ]; then
    echo "ERROR: detector-enabled binary is ${SIZE_BYTES} bytes, over the 2.2 MB cap" >&2
    exit 1
fi
echo "size gate OK"

echo "== 7. release artifact still names the blocking functions =="
"$REPO_ROOT/target/release/hang_watch_demo" parking-cycle 2 2>&1 | tee "$LOG_DIR/demo-release.log"
grep -q "HANG_DEMO_RESULT scenario=parking-cycle status=PASS" "$LOG_DIR/demo-release.log"

# For reference: the fully stripped footprint used by deployment-style builds.
cp "$REPO_ROOT/target/release/hang_watch_demo" "$LOG_DIR/hang_watch_demo.stripped"
if command -v strip >/dev/null 2>&1; then
    strip "$LOG_DIR/hang_watch_demo.stripped"
    STRIPPED_BYTES="$(stat -c%s "$LOG_DIR/hang_watch_demo.stripped")"
    echo "fully stripped size for reference: ${STRIPPED_BYTES} bytes"
fi

echo "VERIFY_HANG_DETECTION_OK"
echo "Evidence logs: $LOG_DIR"
