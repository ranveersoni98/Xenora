#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Deterministic replay gate.
#
# Runs the recorded-failure replay harness
# (crates/loader/tests/failure_replay.rs) and requires that:
#   1. the harness still asserts the written artifact equals the rendered
#      report, so a record is actually persisted;
#   2. the report reconstructed from the recorded inputs renders byte-for-byte
#      identically to the record;
#   3. a different seed renders a different report (the non-vacuity control);
#   4. exactly one test runs and passes, so an empty filter cannot pass.
#
# The harness owns the runtime comparisons; this gate makes sure those
# comparisons are present and that they actually executed.
#
# Usage: scripts/deterministic-replay-gate.sh [--json] [--timeout SECONDS]
#                                            [--check-only]
#
# Exit status: 0 on success, 1 on a failed check, 124 on timeout, 2 on usage.

set -uo pipefail

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
HARNESS="crates/loader/tests/failure_replay.rs"
TEST_NAME="a_recorded_failure_replays_byte_for_byte"
PACKAGE="xenora-loader"
TIMEOUT_SECONDS=1800
JSON=0
CHECK_ONLY=0

usage() {
    sed -n '2,21p' "${BASH_SOURCE[0]}" | sed 's/^# \{0,1\}//'
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --json) JSON=1 ;;
        --check-only) CHECK_ONLY=1 ;;
        --timeout)
            shift
            if [ "$#" -eq 0 ] || ! [[ "${1:-}" =~ ^[0-9]+$ ]]; then
                echo "error: --timeout needs a whole number of seconds" >&2
                exit 2
            fi
            TIMEOUT_SECONDS="$1"
            ;;
        --timeout=*)
            value="${1#--timeout=}"
            if ! [[ "$value" =~ ^[0-9]+$ ]]; then
                echo "error: --timeout needs a whole number of seconds" >&2
                exit 2
            fi
            TIMEOUT_SECONDS="$value"
            ;;
        -h|--help) usage; exit 0 ;;
        *)
            echo "error: unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

cd "$ROOT" || exit 2

LOG="$(mktemp "${TMPDIR:-/tmp}/xenora-replay-gate.XXXXXX")"
trap 'rm -f "$LOG"' EXIT

CHECK_NAMES=()
CHECK_OKS=()
CHECK_DETAILS=()

record() { # name ok detail
    CHECK_NAMES+=("$1")
    CHECK_OKS+=("$2")
    CHECK_DETAILS+=("$3")
}

json_escape() {
    printf '%s' "$1" | tr '\n' ' ' | sed -e 's/\\/\\\\/g' -e 's/"/\\"/g' -e 's/\t/\\t/g'
}

FAILED=0
fail_check() {
    record "$1" 0 "$2"
    FAILED=1
}
pass_check() { record "$1" 1 "$2"; }

# --- Structural checks -----------------------------------------------------
if [ -f "$HARNESS" ]; then
    pass_check "harness source" "$HARNESS exists"
else
    fail_check "harness source" "$HARNESS is missing"
fi

assert_present() { # label pattern
    if [ ! -f "$HARNESS" ]; then
        fail_check "$1" "$HARNESS is missing"
    elif grep -Fq -- "$2" "$HARNESS"; then
        pass_check "$1" "found $2"
    else
        fail_check "$1" "missing assertion: $2"
    fi
}

assert_present "artifact equals rendered report" \
    'assert_eq!(text, recorded.render(), "artifact differs from the report");'
assert_present "replay is byte-for-byte" \
    'assert_eq!(replayed.render(), text, "replay diverged from the record");'
assert_present "different seed diverges" \
    'assert_ne!(other.render(), text, "the seed is not part of the record");'

# --- Execution -------------------------------------------------------------
RUN_EXIT=0
RAN_TESTS=0
PASSED_TESTS=0
ARTIFACT_WRITTEN=0
DURATION=0

run_with_timeout() {
    local seconds="$1"
    shift
    "$@" >"$LOG" 2>&1 &
    local pid=$!
    local waited=0
    while kill -0 "$pid" 2>/dev/null; do
        if [ "$waited" -ge "$seconds" ]; then
            kill -TERM "$pid" 2>/dev/null || true
            sleep 1
            kill -KILL "$pid" 2>/dev/null || true
            wait "$pid" 2>/dev/null || true
            return 124
        fi
        sleep 1
        waited=$((waited + 1))
    done
    wait "$pid"
}

COMMAND=(cargo test --locked -p "$PACKAGE" --test failure_replay "$TEST_NAME"
    -- --exact --nocapture)
COMMAND_TEXT="${COMMAND[*]}"

if [ "$CHECK_ONLY" -eq 1 ]; then
    record "cargo test" 1 "skipped by --check-only"
else
    START="$(date +%s)"
    CARGO_TERM_COLOR=never run_with_timeout "$TIMEOUT_SECONDS" "${COMMAND[@]}"
    RUN_EXIT=$?
    DURATION=$(( $(date +%s) - START ))

    RAN_TESTS="$(sed -n 's/^running \([0-9][0-9]*\) test.*/\1/p' "$LOG" | head -n 1)"
    RAN_TESTS="${RAN_TESTS:-0}"
    PASSED_TESTS="$(sed -n 's/^test result: ok\. \([0-9][0-9]*\) passed.*/\1/p' "$LOG" | head -n 1)"
    PASSED_TESTS="${PASSED_TESTS:-0}"
    if grep -Fq "failure report artifact:" "$LOG"; then
        ARTIFACT_WRITTEN=1
    fi

    if [ "$RUN_EXIT" -eq 124 ]; then
        fail_check "cargo test" "timed out after ${TIMEOUT_SECONDS}s"
    elif [ "$RUN_EXIT" -ne 0 ]; then
        fail_check "cargo test" "exited $RUN_EXIT (see output below)"
    else
        pass_check "cargo test" "harness exited 0 in ${DURATION}s"
    fi

    if [ "$RAN_TESTS" -eq 1 ]; then
        pass_check "one test executed" "running 1 test"
    else
        fail_check "one test executed" "the filter ran $RAN_TESTS test(s), expected 1"
    fi

    if [ "$PASSED_TESTS" -eq 1 ]; then
        pass_check "test passed" "1 passed"
    else
        fail_check "test passed" "$PASSED_TESTS test(s) passed, expected 1"
    fi

    if [ "$ARTIFACT_WRITTEN" -eq 1 ]; then
        pass_check "record written" "the harness persisted the failure artifact before replay"
    else
        fail_check "record written" "no 'failure report artifact:' line; the record may not have been written"
    fi
fi

SUMMARY_OK=0
if [ "$FAILED" -eq 0 ]; then
    SUMMARY_OK=1
fi

# --- Output ----------------------------------------------------------------
if [ "$JSON" -eq 1 ]; then
    printf '{"gate":"deterministic-replay","ok":%s,"harness":%s,"test":%s,"command":%s,"exit_code":%s,"duration_seconds":%s,"checks":[' \
        "$([ "$SUMMARY_OK" -eq 1 ] && echo true || echo false)" \
        "\"$(json_escape "$HARNESS")\"" \
        "\"$(json_escape "$TEST_NAME")\"" \
        "\"$(json_escape "$COMMAND_TEXT")\"" \
        "$RUN_EXIT" "$DURATION"
    first=1
    for i in "${!CHECK_NAMES[@]}"; do
        [ "$first" -eq 1 ] || printf ','
        first=0
        printf '{"name":%s,"ok":%s,"detail":%s}' \
            "\"$(json_escape "${CHECK_NAMES[$i]}")\"" \
            "$([ "${CHECK_OKS[$i]}" -eq 1 ] && echo true || echo false)" \
            "\"$(json_escape "${CHECK_DETAILS[$i]}")\""
    done
    printf ']}\n'
else
    echo "deterministic replay gate"
    for i in "${!CHECK_NAMES[@]}"; do
        if [ "${CHECK_OKS[$i]}" -eq 1 ]; then
            printf '  [ok]   %s: %s\n' "${CHECK_NAMES[$i]}" "${CHECK_DETAILS[$i]}"
        else
            printf '  [FAIL] %s: %s\n' "${CHECK_NAMES[$i]}" "${CHECK_DETAILS[$i]}"
        fi
    done
    if [ "$SUMMARY_OK" -eq 1 ]; then
        echo "RESULT: PASS"
    else
        echo "RESULT: FAIL"
        if [ "$CHECK_ONLY" -eq 0 ] && [ "$RUN_EXIT" -ne 0 ]; then
            echo "--- cargo test output (tail) ---"
            tail -n 40 "$LOG"
            echo "--- end output ---"
        fi
    fi
fi

[ "$SUMMARY_OK" -eq 1 ] || exit 1
exit 0
