#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Energy per completed, correctness-gated CPU workload on Apple Silicon.
# The sampler is powermetrics (root required); the workload is one of the
# repository's CPU-side benchmarks. See README.md in this directory for the
# method, the evidence limits and the comparison template.
set -euo pipefail

cd "$(dirname "$0")/../.."

TARGET=dbt
WORKLOAD=frame-loop
SAMPLES=7
WARMUP=10
LINKING=on
TEST_NAME=bootstrap
LABEL=unlabeled
WINDOW=60
INTERVAL_MS=500
IDLE_SECONDS=10
OUT=
BASELINE=

usage() {
    cat <<'EOF'
Usage: benchmarks/perf_per_watt/run.sh [options]

Measures CPU package energy for a correctness-gated CPU workload and reports
joules per completed work unit. powermetrics needs root: run "sudo -v" first
(or run this script with sudo).

Options:
  --target dbt|tests       Workload family (default: dbt).
  --workload NAME         DBT workload, e.g. frame-loop, add-chain, branch-loop
                          (default: frame-loop).
  --samples N             DBT timed samples per run (default: 7).
  --warmup N              DBT warmup rounds per run (default: 10).
  --linking on|off|paired  DBT block-linking mode (default: on).
  --test NAME             Loader integration test for --target tests
                          (default: bootstrap).
  --label TEXT            Run label, no whitespace (default: unlabeled).
  --seconds N             Measurement window in seconds (default: 60).
  --interval MS           powermetrics sample interval in ms (default: 500).
  --idle N                Idle baseline seconds, 0 disables (default: 10).
  --out FILE              Also write the result record to FILE.
  --baseline FILE         Compare against a record written by --out.
  -h, --help              Show this help.

Examples:
  sudo -v
  benchmarks/perf_per_watt/run.sh --label before --target dbt --workload frame-loop
  benchmarks/perf_per_watt/run.sh --label after --target dbt --workload frame-loop \
      --baseline artifacts/perf-per-watt/before/result.txt
  benchmarks/perf_per_watt/run.sh --label before --target tests --test bootstrap
EOF
}

die() {
    echo "perf-per-watt: $*" >&2
    exit 2
}

is_uint() {
    case "$1" in
    '' | *[!0-9]*) return 1 ;;
    *) return 0 ;;
    esac
}

while [ $# -gt 0 ]; do
    case "$1" in
    --target) [ $# -ge 2 ] || die "--target needs a value"; TARGET=$2; shift 2 ;;
    --workload) [ $# -ge 2 ] || die "--workload needs a value"; WORKLOAD=$2; shift 2 ;;
    --samples) [ $# -ge 2 ] || die "--samples needs a value"; SAMPLES=$2; shift 2 ;;
    --warmup) [ $# -ge 2 ] || die "--warmup needs a value"; WARMUP=$2; shift 2 ;;
    --linking) [ $# -ge 2 ] || die "--linking needs a value"; LINKING=$2; shift 2 ;;
    --test) [ $# -ge 2 ] || die "--test needs a value"; TEST_NAME=$2; shift 2 ;;
    --label) [ $# -ge 2 ] || die "--label needs a value"; LABEL=$2; shift 2 ;;
    --seconds) [ $# -ge 2 ] || die "--seconds needs a value"; WINDOW=$2; shift 2 ;;
    --interval) [ $# -ge 2 ] || die "--interval needs a value"; INTERVAL_MS=$2; shift 2 ;;
    --idle) [ $# -ge 2 ] || die "--idle needs a value"; IDLE_SECONDS=$2; shift 2 ;;
    --out) [ $# -ge 2 ] || die "--out needs a value"; OUT=$2; shift 2 ;;
    --baseline) [ $# -ge 2 ] || die "--baseline needs a value"; BASELINE=$2; shift 2 ;;
    -h | --help) usage; exit 0 ;;
    *) die "unknown option: $1 (try --help)" ;;
    esac
done

case "$TARGET" in dbt | tests) ;; *) die "--target must be dbt or tests" ;; esac
case "$LINKING" in on | off | paired) ;; *) die "--linking must be on, off or paired" ;; esac
for value in "$SAMPLES" "$WARMUP" "$WINDOW" "$INTERVAL_MS" "$IDLE_SECONDS"; do
    is_uint "$value" || die "numeric options must be non-negative integers (got '$value')"
done
[ "$SAMPLES" -gt 0 ] || die "--samples must be at least 1"
[ "$WINDOW" -gt 0 ] || die "--seconds must be at least 1"
[ "$INTERVAL_MS" -gt 0 ] || die "--interval must be at least 1"
case "$LABEL" in *[[:space:]]*) die "--label must not contain whitespace" ;; esac

command -v cargo >/dev/null 2>&1 || die "cargo is not on PATH"

# Timestamp source. macOS ships bash 3.2, whose date has no %N, so use python3
# or perl when available and fall back to whole seconds.
now() {
    if command -v python3 >/dev/null 2>&1; then
        python3 -c 'import time; print("%.3f" % time.time())'
    elif command -v perl >/dev/null 2>&1; then
        perl -MTime::HiRes=time -e 'printf "%.3f", time'
    else
        date +%s
    fi
}

elapsed() {
    awk -v a="$1" -v b="$2" 'BEGIN { printf "%.3f", b - a }'
}

# powermetrics needs root. Keep the workload itself unprivileged so Cargo
# artifacts stay owned by the invoking user.
if [ "$(id -u)" -eq 0 ]; then
    PM=(powermetrics)
else
    command -v powermetrics >/dev/null 2>&1 || die "powermetrics is not installed"
    if ! sudo -n true >/dev/null 2>&1; then
        die "powermetrics needs root; run 'sudo -v' first (or run this script with sudo)"
    fi
    PM=(sudo -n powermetrics)
fi

RUN_DIR="artifacts/perf-per-watt/${LABEL}-$(date +%Y%m%d-%H%M%S)"
mkdir -p "$RUN_DIR"

run_workload() {
    if [ "$TARGET" = dbt ]; then
        XENORA_DBT_BENCH_WORKLOAD="$WORKLOAD" \
            XENORA_DBT_BENCH_LINKING="$LINKING" \
            XENORA_DBT_BENCH_SAMPLES="$SAMPLES" \
            XENORA_DBT_BENCH_WARMUP="$WARMUP" \
            XENORA_DBT_BENCH_PROFILE=0 \
            cargo bench --locked -p xenora-loader --bench dbt_bench --
    else
        cargo test --locked -p xenora-loader --test "$TEST_NAME"
    fi
}

# Work units completed by one successful run. The DBT benchmark prints
# "<name> workload: N guest instructions per sample" and executes every
# workload on the interpreter, cold DBT and warm DBT once per round, plus a
# second linking mode in paired mode. The test target counts passed tests.
extract_units() {
    if [ "$TARGET" = dbt ]; then
        local per_sample rounds engines
        per_sample=$(sed -n 's/.*workload: \([0-9][0-9]*\) guest instructions per sample.*/\1/p' "$1" | head -n 1)
        [ -n "$per_sample" ] || return 1
        rounds=$((SAMPLES + WARMUP))
        engines=3
        [ "$LINKING" = paired ] && engines=6
        echo $((per_sample * rounds * engines))
    else
        local passed
        passed=$(sed -n 's/^test result: ok\. \([0-9][0-9]*\) passed.*/\1/p' "$1" | awk '{ n += $1 } END { print n + 0 }')
        [ "$passed" -gt 0 ] || return 1
        echo "$passed"
    fi
}

# Sum CPU package power over complete sample blocks. The first field is the
# sum in mW, the second the number of samples.
power_totals() {
    awk '
        /Sampled system activity/ {
            if (open) { sum += block; samples++ }
            open = 1; block = 0; next
        }
        /^[[:space:]]*CPU Power:/ {
            value = $3
            gsub(/,/, "", value)
            block += value
        }
        END {
            if (open) { sum += block; samples++ }
            printf "%.3f %d\n", sum, samples
        }
    ' "$1"
}

PM_PID=
start_power() {
    : >"$1"
    # -n 0 samples until interrupted, -b 0 leaves the output unbuffered so an
    # interrupt does not lose the samples taken so far.
    "${PM[@]}" -s cpu_power -i "$INTERVAL_MS" -n 0 -b 0 -o "$1" >/dev/null 2>&1 &
    PM_PID=$!
    sleep 1
}

stop_power() {
    [ -n "$PM_PID" ] || return 0
    kill -INT "$PM_PID" 2>/dev/null || true
    local waits=0
    while kill -0 "$PM_PID" 2>/dev/null && [ "$waits" -lt 10 ]; do
        sleep 1
        waits=$((waits + 1))
    done
    if kill -0 "$PM_PID" 2>/dev/null; then
        kill -KILL "$PM_PID" 2>/dev/null || true
    fi
    wait "$PM_PID" 2>/dev/null || true
    PM_PID=
}

# Correctness gate: the command must exit zero (the DBT benchmark asserts the
# interpreter, cold and warm DBT results in-process) and must report units.
units_of_run=
gate_run() {
    local log=$1
    if ! run_workload >"$log" 2>&1; then
        return 1
    fi
    units_of_run=$(extract_units "$log") || return 1
    [ "$units_of_run" -gt 0 ]
}

echo "perf-per-watt: label=$LABEL target=$TARGET interval=${INTERVAL_MS}ms window=${WINDOW}s"
echo "perf-per-watt: artifacts in $RUN_DIR"

if ! gate_run "$RUN_DIR/preflight.log"; then
    echo "perf-per-watt: correctness gate failed on the preflight run; no measurement taken" >&2
    tail -n 20 "$RUN_DIR/preflight.log" >&2 || true
    exit 1
fi
UNITS_PER_RUN=$units_of_run
echo "perf-per-watt: preflight passed, $UNITS_PER_RUN work units per run"

IDLE_W=0
IDLE_WINDOW=0
if [ "$IDLE_SECONDS" -gt 0 ]; then
    start_power "$RUN_DIR/idle.power"
    sleep "$IDLE_SECONDS"
    stop_power
    idle_stats=$(power_totals "$RUN_DIR/idle.power")
    idle_sum=${idle_stats% *}
    idle_samples=${idle_stats#* }
    [ "$idle_samples" -gt 0 ] || die "powermetrics produced no idle samples"
    IDLE_WINDOW=$(awk -v n="$idle_samples" -v i="$INTERVAL_MS" 'BEGIN { printf "%.3f", n * i / 1000 }')
    IDLE_W=$(awk -v s="$idle_sum" -v w="$IDLE_WINDOW" 'BEGIN { printf "%.6f", s / 1000 / w }')
    echo "perf-per-watt: idle baseline ${IDLE_W} W over ${IDLE_WINDOW}s"
fi

units=0
runs=0
start_power "$RUN_DIR/workload.power"
started=$(now)
while :; do
    current=$(elapsed "$started" "$(now)")
    if ! awk -v e="$current" -v w="$WINDOW" 'BEGIN { exit !(e < w) }'; then
        break
    fi
    if ! gate_run "$RUN_DIR/run.log"; then
        stop_power
        echo "perf-per-watt: correctness gate failed during measurement; discarding the run" >&2
        tail -n 20 "$RUN_DIR/run.log" >&2 || true
        exit 1
    fi
    units=$((units + units_of_run))
    runs=$((runs + 1))
done
finished=$(now)
stop_power
wall=$(elapsed "$started" "$finished")
[ "$runs" -gt 0 ] || die "no completed run inside the measurement window"
[ "$units" -gt 0 ] || die "no work units were counted"

workload_stats=$(power_totals "$RUN_DIR/workload.power")
power_sum=${workload_stats% *}
samples=${workload_stats#* }
[ "$samples" -gt 0 ] || die "powermetrics produced no workload samples"

# The sampler started before the workload and stopped after it. Refuse a
# measurement whose sample coverage is clearly shorter than the workload.
if ! awk -v n="$samples" -v i="$INTERVAL_MS" -v w="$wall" 'BEGIN { exit !(n * i / 1000 >= w - 2 * i / 1000) }'; then
    die "powermetrics covered $samples samples, too few for a ${wall}s workload; no measurement"
fi
sample_window=$(awk -v n="$samples" -v i="$INTERVAL_MS" 'BEGIN { printf "%.3f", n * i / 1000 }')
gross_j=$(awk -v s="$power_sum" -v i="$INTERVAL_MS" 'BEGIN { printf "%.6f", s * i / 1000 / 1000 }')
idle_j=$(awk -v w="$IDLE_W" -v t="$sample_window" 'BEGIN { printf "%.6f", w * t }')
net_j=$(awk -v g="$gross_j" -v b="$idle_j" 'BEGIN { v = g - b; if (v < 0) v = 0; printf "%.6f", v }')
avg_w=$(awk -v g="$gross_j" -v t="$sample_window" 'BEGIN { printf "%.4f", g / t }')
j_per_unit=$(awk -v e="$net_j" -v u="$units" 'BEGIN { printf "%.6e", e / u }')
gross_j_per_unit=$(awk -v e="$gross_j" -v u="$units" 'BEGIN { printf "%.6e", e / u }')
units_per_s=$(awk -v u="$units" -v t="$wall" 'BEGIN { printf "%.2f", u / t }')

{
    printf 'label=%s target=%s workload=%s linking=%s samples=%s warmup=%s\n' \
        "$LABEL" "$TARGET" "$WORKLOAD" "$LINKING" "$SAMPLES" "$WARMUP"
    printf 'interval_ms=%s sample_window_s=%s wall_s=%s runs=%s units=%s\n' \
        "$INTERVAL_MS" "$sample_window" "$wall" "$runs" "$units"
    printf 'energy_gross_j=%s idle_w=%s idle_energy_j=%s energy_net_j=%s\n' \
        "$gross_j" "$IDLE_W" "$idle_j" "$net_j"
    printf 'avg_cpu_w=%s j_per_unit=%s gross_j_per_unit=%s units_per_s=%s\n' \
        "$avg_w" "$j_per_unit" "$gross_j_per_unit" "$units_per_s"
} >"$RUN_DIR/result.txt"
if [ -n "$OUT" ]; then
    cp "$RUN_DIR/result.txt" "$OUT"
fi

echo
echo "| Label | Target | Energy (J, gross) | Idle energy (J) | Energy (J, net) | Wall time (s) | Runs | Work units | J/unit (net) | Units/s | Avg CPU (W) |"
echo "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: | ---: |"
printf '| %s | %s | %s | %s | %s | %s | %s | %s | %s | %s | %s |\n' \
    "$LABEL" "$TARGET" "$gross_j" "$idle_j" "$net_j" "$wall" "$runs" "$units" "$j_per_unit" "$units_per_s" "$avg_w"

if [ -n "$BASELINE" ]; then
    [ -f "$BASELINE" ] || die "baseline record not found: $BASELINE"
    field() { tr ' ' '\n' <"$2" | sed -n "s/^$1=//p" | head -n 1; }
    base_label=$(field label "$BASELINE")
    base_jpu=$(field j_per_unit "$BASELINE")
    base_units=$(field units "$BASELINE")
    [ -n "$base_jpu" ] || die "baseline record has no j_per_unit: $BASELINE"
    echo
    echo "Comparison (lower J/unit is better):"
    printf '  before (%s): %s J/unit over %s units\n' "$base_label" "$base_jpu" "$base_units"
    printf '  after  (%s): %s J/unit over %s units\n' "$LABEL" "$j_per_unit" "$units"
    awk -v b="$base_jpu" -v a="$j_per_unit" 'BEGIN {
        if (b <= 0) { print "  change: undefined (baseline J/unit is zero)"; exit }
        printf "  change: %+.1f%% energy per work unit\n", (a - b) / b * 100
    }'
fi

echo
echo "perf-per-watt: record written to $RUN_DIR/result.txt"
