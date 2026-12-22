#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Correctness-gated P0 profiling harness for Xenora.
#
# Every measurement row is produced only after its workload has passed a
# correctness check in this same run. Rows that need a GPU job, root
# (powermetrics) or a running title are listed but skipped, with the reason.
#
# Runnable today without a GPU job or root:
#   platform facts, dbt_bench throughput, peak footprint/compression,
#   PGO evaluation, xctrace CPU Counters/System Trace/Allocations traces,
#   a 30-60 minute thermal-stability run.
#
# See README.md in this directory for the method and the evidence limits.

set -euo pipefail

SCRIPT=$(cd "$(dirname "$0")" && pwd)/$(basename "$0")
cd "$(dirname "$0")/../.."
ROOT=$PWD

LABEL=unlabeled
GROUP=all
DRY_RUN=0
SELF_TEST=0
MINUTES=30
SECONDS_LIMIT=30
WORKLOAD=frame-loop
LINKING=on
SAMPLES=21
WARMUP=5
OUT_DIR=
MODE=run

usage() {
    cat <<'EOF'
Usage: benchmarks/profiling/profile.sh [options]

Prints or runs the P0 measurement catalog. A measurement is reported only
after its workload passed correctness in the same run.

Options:
  --list                  Print the metric catalog (metric, method, command,
                          units, availability) and exit.
  --dry-run               Print what each row would do without running it.
  --group NAME            platform | technique | research | power | all
                          (default: all).
  --label TEXT            Run label, no whitespace (default: unlabeled).
  --out DIR               Write the run record to DIR instead of
                          artifacts/profiling/<label>-<timestamp>.
  --workload NAME         dbt_bench workload (default: frame-loop).
  --linking on|off|paired dbt_bench linking mode (default: on).
  --samples N             dbt_bench timed samples (default: 21).
  --warmup N              dbt_bench warmup rounds (default: 5).
  --seconds N             Trace time limit for xctrace rows (default: 30).
  --minutes N             Thermal-stability duration (default: 30).
  --self-test             Prove the gate refuses a failing workload.
  -h, --help              Show this help.

Examples:
  benchmarks/profiling/profile.sh --list
  benchmarks/profiling/profile.sh --dry-run
  benchmarks/profiling/profile.sh --group platform
  benchmarks/profiling/profile.sh --group technique
  benchmarks/profiling/profile.sh --group power --minutes 45 --label thermal
  benchmarks/profiling/profile.sh --self-test
EOF
}

die() {
    echo "profile: $*" >&2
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
    --list) MODE=list; shift ;;
    --dry-run) DRY_RUN=1; shift ;;
    --self-test) SELF_TEST=1; shift ;;
    --group) [ $# -ge 2 ] || die "--group needs a value"; GROUP=$2; shift 2 ;;
    --label) [ $# -ge 2 ] || die "--label needs a value"; LABEL=$2; shift 2 ;;
    --out) [ $# -ge 2 ] || die "--out needs a value"; OUT_DIR=$2; shift 2 ;;
    --workload) [ $# -ge 2 ] || die "--workload needs a value"; WORKLOAD=$2; shift 2 ;;
    --linking) [ $# -ge 2 ] || die "--linking needs a value"; LINKING=$2; shift 2 ;;
    --samples) [ $# -ge 2 ] || die "--samples needs a value"; SAMPLES=$2; shift 2 ;;
    --warmup) [ $# -ge 2 ] || die "--warmup needs a value"; WARMUP=$2; shift 2 ;;
    --seconds) [ $# -ge 2 ] || die "--seconds needs a value"; SECONDS_LIMIT=$2; shift 2 ;;
    --minutes) [ $# -ge 2 ] || die "--minutes needs a value"; MINUTES=$2; shift 2 ;;
    -h | --help) usage; exit 0 ;;
    *) die "unknown option: $1 (try --help)" ;;
    esac
done

case "$GROUP" in platform | technique | research | power | all) ;; *) die "--group must be platform, technique, research, power or all" ;; esac
case "$LINKING" in on | off | paired) ;; *) die "--linking must be on, off or paired" ;; esac
for value in "$SAMPLES" "$WARMUP" "$SECONDS_LIMIT" "$MINUTES"; do
    is_uint "$value" || die "numeric options must be non-negative integers (got '$value')"
done
[ "$SAMPLES" -gt 0 ] || die "--samples must be at least 1"
[ "$SECONDS_LIMIT" -gt 0 ] || die "--seconds must be at least 1"
case "$LABEL" in *[[:space:]]*) die "--label must not contain whitespace" ;; esac

# ---------------------------------------------------------------------------
# Catalog. One row per P0 measurement:
#   id|group|metric|method|command|units|needs|gate
# needs: now     - runs unprivileged on the CPU
#        xctrace - runs unprivileged with Instruments/xctrace
#        long    - runs for --minutes
#        sudo    - needs root (powermetrics) and is not run here
#        gpu     - needs a GPU job and is not run here
#        title   - needs the running title and is not run here
# gate:  dbt | frame | none
# ---------------------------------------------------------------------------
catalog() {
    cat <<'EOF'
cache_line|platform|Cache line size|sysctl host query|sysctl -n hw.cachelinesize|bytes|now|none
cpu_topology|platform|P-core and E-core topology, L1/L2 sizes|sysctl host query|sysctl -n hw.nperflevels hw.perflevel0.name hw.perflevel0.physicalcpu hw.perflevel0.l1icachesize hw.perflevel0.l1dcachesize hw.perflevel0.l2cachesize hw.perflevel1.name hw.perflevel1.physicalcpu hw.perflevel1.l1icachesize hw.perflevel1.l1dcachesize hw.perflevel1.l2cachesize|cores, bytes|now|none
cpu_brand|platform|CPU model|sysctl host query|sysctl -n machdep.cpu.brand_string|text|now|none
memory_size|platform|Physical memory|sysctl host query|sysctl -n hw.memsize|bytes|now|none
gpu_cores|platform|GPU core count|system_profiler|system_profiler SPDisplaysDataType|cores|now|none
dbt_throughput|technique|DBT throughput (interpreter, cold, warm)|dbt_bench median MIPS|cargo bench --locked -p xenora-loader --bench dbt_bench|MIPS|now|dbt
pgo|technique|PGO effect on DBT throughput|profile-generate run then profile-use rebuild of dbt_bench|RUSTFLAGS=-Cprofile-generate=DIR cargo bench --locked -p xenora-loader --bench dbt_bench|percent MIPS|now|dbt
icache|technique|Instruction-cache misses|CPU Counters trace of gated dbt_bench|xcrun xctrace record --template 'CPU Counters' --launch -- cargo bench --locked -p xenora-loader --bench dbt_bench|L1I misses, MPKI|xctrace|dbt
branch_mispredict|technique|Branch mispredictions|CPU Counters trace of gated dbt_bench|xcrun xctrace record --template 'CPU Counters' --launch -- cargo bench --locked -p xenora-loader --bench dbt_bench|mispredicts, MPKI|xctrace|dbt
cpu_stalls|technique|CPU stall breakdown (computation, memory, synchronization)|CPU Counters trace of gated dbt_bench|xcrun xctrace record --template 'CPU Counters' --launch -- cargo bench --locked -p xenora-loader --bench dbt_bench|percent cycles|xctrace|dbt
gpu_sync|research|CPU time blocked on GPU completion|RunProfile wait_seconds against gpu_seconds|MTL_DEBUG_LAYER=0 cargo bench -p xenora-benchmarks --bench frame_multipass|ms CPU per ms GPU|gpu|frame
gpu_idle|research|GPU idle share of the timeline|one minus summed gpu_seconds over wall time|MTL_DEBUG_LAYER=0 cargo bench -p xenora-benchmarks --bench frame_multipass|percent|gpu|frame
submit_overhead|research|Command-buffer submission overhead|RunProfile commit_seconds per submission|MTL_DEBUG_LAYER=0 cargo bench -p xenora-benchmarks --bench frame_multipass|us per submission|gpu|frame
redundant_transfers|research|Redundant memory transfers|uploaded plus read-back bytes over unique bytes per frame|MTL_DEBUG_LAYER=0 cargo bench -p xenora-benchmarks --bench frame_multipass|bytes per frame, ratio|gpu|frame
energy_per_work|power|Completed synthetic workloads per joule|perf_per_watt energy measurement|sudo -v; benchmarks/perf_per_watt/run.sh --target dbt --workload frame-loop|J per work unit|sudo|dbt
wakeups|power|CPU wakeups per second, idle and active|powermetrics interrupt and wakeup counters|sudo powermetrics --samplers cpu_power -i 500 -n 20|wakeups/s|sudo|none
thermal_stability|power|Thermal stability over 30-60 minutes|repeated gated dbt_bench with thermal sampling|benchmarks/profiling/profile.sh --group power --minutes 30|MIPS drift, thermal state|long|dbt
mem_traffic|power|Memory read and write traffic per workload|System Trace VM activity on gated dbt_bench|xcrun xctrace record --template 'System Trace' --launch -- cargo bench --locked -p xenora-loader --bench dbt_bench|bytes|xctrace|dbt
footprint|power|Peak footprint and compression|time -l, then footprint --swapped on a live gated dbt_bench|/usr/bin/time -l cargo bench --locked -p xenora-loader --bench dbt_bench|MB peak RSS, MB compressed|now|dbt
allocations|power|Allocations per completed workload|Allocations trace of gated dbt_bench|xcrun xctrace record --template 'Allocations' --launch -- cargo bench --locked -p xenora-loader --bench dbt_bench|allocations per workload|xctrace|dbt
battery|power|Battery throughput and energy|powermetrics battery sampler with pmset state|sudo powermetrics --samplers battery -i 1000 -n 60|mW, J|sudo|none
frame_pacing|power|Frame pacing median, p95, p99 and worst|frame_multipass per-frame report|MTL_DEBUG_LAYER=0 cargo bench -p xenora-benchmarks --bench frame_multipass|ms|gpu|frame
background|power|Background CPU and GPU when minimized|powermetrics while the title is minimized|sudo powermetrics --samplers cpu_power,gpu_power -i 1000|percent CPU, percent GPU|title|none
core_activity|power|P-core and E-core activity|powermetrics CPU residency or System Trace|sudo powermetrics --samplers cpu_power -i 500 -n 20|percent residency|sudo|none
EOF
}

availability() {
    case "$1" in
    now) echo "runnable now" ;;
    xctrace) echo "runnable with xctrace (Instruments permission may be required)" ;;
    long) echo "long run (30-60 min), opt in with --minutes" ;;
    sudo) echo "needs sudo (powermetrics) - not run" ;;
    gpu) echo "needs a GPU job - not run" ;;
    title) echo "needs the running title - not run" ;;
    *) echo "unknown" ;;
    esac
}

print_catalog() {
    printf '| Metric | Method | Command | Units | Availability |\n'
    printf '| --- | --- | --- | --- | --- |\n'
    while IFS='|' read -r id group metric method command units needs gate; do
        printf '| %s | %s | `%s` | %s | %s |\n' "$metric" "$method" "$command" "$units" "$(availability "$needs")"
    done < <(catalog)
}

# ---------------------------------------------------------------------------
# Run record
# ---------------------------------------------------------------------------
if [ "$MODE" = list ]; then
    print_catalog
    exit 0
fi

if [ -n "$OUT_DIR" ]; then
    RUN_DIR=$OUT_DIR
else
    RUN_DIR="artifacts/profiling/${LABEL}-$(date +%Y%m%d-%H%M%S)"
fi
mkdir -p "$RUN_DIR"
ROWS=$RUN_DIR/rows.tsv
: >"$ROWS"

report() {
    local id=$1 status=$2 value=$3 note=$4
    value=$(printf '%s' "$value" | tr '|\n' '/ ')
    note=$(printf '%s' "$note" | tr '|\n' '/ ')
    printf '%s|%s|%s|%s\n' "$id" "$status" "$value" "$note" >>"$ROWS"
}

row_field() {
    printf '%s' "$1" | cut -d'|' -f"$2"
}

record_host() {
    {
        echo "date=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        echo "command=$SCRIPT $*"
        echo "uname=$(uname -a)"
        echo "macos=$(sw_vers -productVersion 2>/dev/null || echo unknown)"
        echo "cpu=$(sysctl -n machdep.cpu.brand_string 2>/dev/null || echo unknown)"
        echo "cacheline=$(sysctl -n hw.cachelinesize 2>/dev/null || echo unknown)"
        echo "p_cores=$(sysctl -n hw.perflevel0.physicalcpu 2>/dev/null || echo unknown)"
        echo "e_cores=$(sysctl -n hw.perflevel1.physicalcpu 2>/dev/null || echo unknown)"
        echo "git_head=$(git rev-parse HEAD 2>/dev/null || echo unknown)"
        echo "git_dirty=$(git status --porcelain 2>/dev/null | wc -l | tr -d ' ')"
        echo "workload=$WORKLOAD linking=$LINKING samples=$SAMPLES warmup=$WARMUP"
    } >"$RUN_DIR/host.txt"
}

record_host "$@"
echo "profile: label=$LABEL group=$GROUP artifacts in $RUN_DIR"
if [ "$DRY_RUN" = 1 ]; then
    echo "profile: dry run; nothing is executed and no value is measured"
fi

# ---------------------------------------------------------------------------
# Correctness gate
# ---------------------------------------------------------------------------
DBT_BIN=
GATE_DBT=unknown

ensure_dbt_bin() {
    if [ -n "$DBT_BIN" ] && [ -x "$DBT_BIN" ]; then
        return 0
    fi
    local json=$RUN_DIR/dbt-build.json
    if ! cargo bench --locked -p xenora-loader --bench dbt_bench --no-run --message-format=json >"$json" 2>"$RUN_DIR/dbt-build.err"; then
        echo "profile: could not build dbt_bench; see $RUN_DIR/dbt-build.err" >&2
        return 1
    fi
    DBT_BIN=$(sed -n 's/.*"executable":"\([^"]*dbt_bench[^"]*\)".*/\1/p' "$json" | tail -n 1)
    [ -n "$DBT_BIN" ] && [ -x "$DBT_BIN" ]
}

run_dbt() {
    ensure_dbt_bin || return 1
    XENORA_DBT_BENCH_WORKLOAD="$WORKLOAD" \
        XENORA_DBT_BENCH_LINKING="$LINKING" \
        XENORA_DBT_BENCH_SAMPLES="$SAMPLES" \
        XENORA_DBT_BENCH_WARMUP="$WARMUP" \
        XENORA_DBT_BENCH_PROFILE=0 \
        "$DBT_BIN"
}

run_dbt_cargo() {
    XENORA_DBT_BENCH_WORKLOAD="$WORKLOAD" \
        XENORA_DBT_BENCH_LINKING="$LINKING" \
        XENORA_DBT_BENCH_SAMPLES="$SAMPLES" \
        XENORA_DBT_BENCH_WARMUP="$WARMUP" \
        XENORA_DBT_BENCH_PROFILE=0 \
        cargo bench --locked -p xenora-loader --bench dbt_bench --
}

# A workload passes the gate when it exits zero and its own checked output
# reports a nonzero guest-instruction count. dbt_bench asserts in-process that
# the interpreter, cold DBT and warm DBT agree on exit reason, registers,
# memory and instruction count.
units_of() {
    sed -n 's/.*workload: \([0-9][0-9]*\) guest instructions per sample.*/\1/p' "$1" | head -n 1
}

warm_mips() {
    sed -n 's/^Warm DBT: .*median \([0-9][0-9.]*\) MIPS.*/\1/p' "$1" | head -n 1
}

gate_log() {
    local log=$1 units
    units=$(units_of "$log")
    [ -n "$units" ] && [ "$units" -gt 0 ]
}

gate_dbt() {
    case "$GATE_DBT" in
    pass) return 0 ;;
    fail) return 1 ;;
    esac
    echo "gate: dbt_bench $WORKLOAD must pass before any technique row"
    if run_dbt >"$RUN_DIR/gate-dbt.log" 2>&1 && gate_log "$RUN_DIR/gate-dbt.log"; then
        GATE_DBT=pass
        echo "gate: passed ($(units_of "$RUN_DIR/gate-dbt.log") guest instructions per sample)"
        return 0
    fi
    GATE_DBT=fail
    echo "gate: FAILED; rows that depend on it are refused (see $RUN_DIR/gate-dbt.log)" >&2
    return 1
}

refuse() {
    report "$1" refused - "$2"
}

# ---------------------------------------------------------------------------
# Measurements
# ---------------------------------------------------------------------------
measure_platform() {
    local id=$1 cmd=$2 units=$3 out
    if [ "$DRY_RUN" = 1 ]; then
        report "$id" dry-run - "would run: $cmd"
        return 0
    fi
    if ! out=$(eval "$cmd" 2>&1); then
        report "$id" failed - "command failed: $cmd"
        return 0
    fi
    report "$id" measured "$(printf '%s' "$out" | tr '\n' ' ' | cut -c1-240)" "$units"
}

measure_gpu_cores() {
    if [ "$DRY_RUN" = 1 ]; then
        report gpu_cores dry-run - "would run: system_profiler SPDisplaysDataType"
        return 0
    fi
    local out chip cores
    out=$(system_profiler SPDisplaysDataType 2>/dev/null || true)
    chip=$(printf '%s\n' "$out" | sed -n 's/.*Chipset Model: //p' | head -n 1)
    cores=$(printf '%s\n' "$out" | sed -n 's/.*Total Number of Cores: //p' | head -n 1)
    if [ -z "$cores" ]; then
        report gpu_cores failed - "system_profiler reported no GPU cores"
        return 0
    fi
    report gpu_cores measured "$chip: $cores cores" "cores"
}

measure_cpu_topology() {
    if [ "$DRY_RUN" = 1 ]; then
        report cpu_topology dry-run - "would query hw.perflevel*"
        return 0
    fi
    local levels index name cores l1i l1d l2 parts=
    levels=$(sysctl -n hw.nperflevels 2>/dev/null || echo 0)
    index=0
    while [ "$index" -lt "$levels" ]; do
        name=$(sysctl -n "hw.perflevel$index.name" 2>/dev/null || echo unknown)
        cores=$(sysctl -n "hw.perflevel$index.physicalcpu" 2>/dev/null || echo '?')
        l1i=$(sysctl -n "hw.perflevel$index.l1icachesize" 2>/dev/null || echo '?')
        l1d=$(sysctl -n "hw.perflevel$index.l1dcachesize" 2>/dev/null || echo '?')
        l2=$(sysctl -n "hw.perflevel$index.l2cachesize" 2>/dev/null || echo '?')
        parts="$parts$name ${cores}c L1I ${l1i}B L1D ${l1d}B L2 ${l2}B; "
        index=$((index + 1))
    done
    report cpu_topology measured "$levels levels: $parts" "cores, bytes"
}

measure_dbt_throughput() {
    if [ "$DRY_RUN" = 1 ]; then report dbt_throughput dry-run - "would gate then run dbt_bench"; return 0; fi
    gate_dbt || { refuse dbt_throughput "correctness gate failed"; return 0; }
    local log=$RUN_DIR/dbt-throughput.log warm cold interp
    if ! run_dbt >"$log" 2>&1 || ! gate_log "$log"; then
        refuse dbt_throughput "the measured run did not pass its own check"
        return 0
    fi
    interp=$(sed -n 's/^Interpreter: .*median \([0-9][0-9.]*\) MIPS.*/\1/p' "$log" | head -n 1)
    cold=$(sed -n 's/^Cold DBT: .*median \([0-9][0-9.]*\) MIPS.*/\1/p' "$log" | head -n 1)
    warm=$(warm_mips "$log")
    report dbt_throughput measured "interp $interp, cold $cold, warm $warm" "MIPS; logs in $RUN_DIR"
}

measure_footprint() {
    if [ "$DRY_RUN" = 1 ]; then report footprint dry-run - "would gate then run time -l and footprint"; return 0; fi
    gate_dbt || { refuse footprint "correctness gate failed"; return 0; }
    local log=$RUN_DIR/footprint.log
    if ! /usr/bin/time -l env \
        XENORA_DBT_BENCH_WORKLOAD="$WORKLOAD" XENORA_DBT_BENCH_LINKING="$LINKING" \
        XENORA_DBT_BENCH_SAMPLES="$SAMPLES" XENORA_DBT_BENCH_WARMUP="$WARMUP" \
        XENORA_DBT_BENCH_PROFILE=0 "$DBT_BIN" >"$log" 2>&1 || ! gate_log "$log"; then
        refuse footprint "the measured run did not pass its own check"
        return 0
    fi
    local rss peak instr cycles vc ivc
    rss=$(awk '/maximum resident set size/ { print $1; exit }' "$log")
    peak=$(awk '/peak memory footprint/ { print $1; exit }' "$log")
    instr=$(awk '/instructions retired/ { print $1; exit }' "$log")
    cycles=$(awk '/cycles elapsed/ { print $1; exit }' "$log")
    vc=$(awk '/voluntary context switches/ { print $1; exit }' "$log")
    ivc=$(awk '/involuntary context switches/ { print $1; exit }' "$log")

    # Compression: sample footprint --swapped while a second gated run is live.
    local compressed="not sampled" sampled=0
    XENORA_DBT_BENCH_WORKLOAD="$WORKLOAD" XENORA_DBT_BENCH_LINKING="$LINKING" \
        XENORA_DBT_BENCH_SAMPLES="$SAMPLES" XENORA_DBT_BENCH_WARMUP="$WARMUP" \
        XENORA_DBT_BENCH_PROFILE=0 "$DBT_BIN" >"$RUN_DIR/footprint-live.log" 2>&1 &
    local pid=$!
    sleep 1
    if kill -0 "$pid" 2>/dev/null && command -v footprint >/dev/null 2>&1; then
        if footprint --swapped -p "$pid" >"$RUN_DIR/footprint-live.txt" 2>&1; then
            compressed=$(awk '/TOTAL/ { print $3 " " $4; exit }' "$RUN_DIR/footprint-live.txt")
            [ -n "$compressed" ] && sampled=1
        fi
    fi
    wait "$pid" || true
    if [ "$sampled" = 0 ]; then
        compressed="not sampled (run ended before sampling)"
    fi
    local ipc=-
    if [ -n "$instr" ] && [ -n "$cycles" ] && [ "$cycles" -gt 0 ]; then
        ipc=$(awk -v i="$instr" -v c="$cycles" 'BEGIN { printf "%.3f", i / c }')
    fi
    report footprint measured "rss ${rss}B peak ${peak}B compressed $compressed ipc $ipc ctx $vc/$ivc" "bytes, IPC, context switches"
}

measure_pgo() {
    if [ "$DRY_RUN" = 1 ]; then report pgo dry-run - "would build two PGO variants and compare"; return 0; fi
    gate_dbt || { refuse pgo "correctness gate failed"; return 0; }
    local profdata
    profdata=$(command -v llvm-profdata 2>/dev/null || xcrun -f llvm-profdata 2>/dev/null || true)
    if [ -z "$profdata" ]; then
        report pgo skipped - "llvm-profdata not found (install the Rust llvm-tools component)"
        return 0
    fi
    local baseline dir=$RUN_DIR/pgo
    baseline=$(warm_mips "$RUN_DIR/gate-dbt.log")
    mkdir -p "$dir"
    if ! RUSTFLAGS="-Cprofile-generate=$dir" run_dbt_cargo >"$RUN_DIR/pgo-generate.log" 2>&1 || ! gate_log "$RUN_DIR/pgo-generate.log"; then
        refuse pgo "the instrumented run did not pass its own check"
        return 0
    fi
    if ! "$profdata" merge -o "$dir/merged.profdata" "$dir"/*.profraw >"$RUN_DIR/pgo-merge.log" 2>&1; then
        refuse pgo "llvm-profdata merge failed"
        return 0
    fi
    if ! RUSTFLAGS="-Cprofile-use=$dir/merged.profdata" run_dbt_cargo >"$RUN_DIR/pgo-use.log" 2>&1 || ! gate_log "$RUN_DIR/pgo-use.log"; then
        refuse pgo "the profile-use run did not pass its own check"
        return 0
    fi
    local tuned
    tuned=$(warm_mips "$RUN_DIR/pgo-use.log")
    if [ -z "$baseline" ] || [ -z "$tuned" ]; then
        report pgo measured "baseline $baseline, pgo $tuned" "MIPS; missing one side"
        return 0
    fi
    local change
    change=$(awk -v b="$baseline" -v t="$tuned" 'BEGIN { if (b > 0) printf "%+.1f", (t - b) / b * 100; else print "n/a" }')
    report pgo measured "warm $baseline -> $tuned ($change%)" "MIPS; same host, two rebuilds"
}

measure_xctrace() {
    local id=$1 template=$2
    if [ "$DRY_RUN" = 1 ]; then report "$id" dry-run - "would gate then record a $template trace"; return 0; fi
    gate_dbt || { refuse "$id" "correctness gate failed"; return 0; }
    if ! command -v xcrun >/dev/null 2>&1; then
        report "$id" skipped - "xcrun not found"
        return 0
    fi
    ensure_dbt_bin || { refuse "$id" "the benchmark binary is unavailable"; return 0; }
    local trace=$RUN_DIR/$id.trace
    if ! XENORA_DBT_BENCH_WORKLOAD="$WORKLOAD" XENORA_DBT_BENCH_LINKING="$LINKING" \
        XENORA_DBT_BENCH_SAMPLES="$SAMPLES" XENORA_DBT_BENCH_WARMUP="$WARMUP" \
        XENORA_DBT_BENCH_PROFILE=0 \
        xcrun xctrace record --template "$template" --time-limit "${SECONDS_LIMIT}s" \
        --output "$trace" --launch -- "$DBT_BIN" >"$RUN_DIR/$id.xctrace.log" 2>&1; then
        report "$id" failed - "xctrace record failed; see $RUN_DIR/$id.xctrace.log"
        return 0
    fi
    xcrun xctrace export --input "$trace" --toc --output "$trace.toc.xml" >/dev/null 2>&1 || true
    report "$id" measured "$(basename "$trace")" "trace recorded; export counters from it"
}

median_of() {
    sort -n | awk '{ a[NR] = $1 } END {
        if (NR == 0) exit
        if (NR % 2) print a[(NR + 1) / 2]
        else printf "%.3f", (a[NR / 2] + a[NR / 2 + 1]) / 2
    }'
}

# Median warm MIPS in the first third against the last third of the log.
thermal_drift() {
    local file=$1 n third first last
    n=$(wc -l <"$file" | tr -d ' ')
    [ "$n" -ge 6 ] || { echo "n/a"; return 0; }
    third=$((n / 3))
    first=$(head -n "$third" "$file" | awk '{ print $2 }' | median_of)
    last=$(tail -n "$third" "$file" | awk '{ print $2 }' | median_of)
    awk -v a="$first" -v b="$last" 'BEGIN {
        if (a > 0) printf "%+.1f", (b - a) / a * 100; else print "n/a"
    }'
}

measure_thermal() {
    if [ "$DRY_RUN" = 1 ]; then report thermal_stability dry-run - "would run gated dbt for $MINUTES minutes"; return 0; fi
    gate_dbt || { refuse thermal_stability "correctness gate failed"; return 0; }
    local sampler=
    if command -v clang >/dev/null 2>&1 && [ -f scripts/perf-host-thermal.m ]; then
        if clang -fobjc-arc -framework Foundation scripts/perf-host-thermal.m -o "$RUN_DIR/xenora-thermal" >/dev/null 2>&1; then
            sampler=$RUN_DIR/xenora-thermal
        fi
    fi
    local log=$RUN_DIR/thermal.log
    : >"$log"
    local deadline round=0 mips
    deadline=$(($(date +%s) + MINUTES * 60))
    echo "thermal: running gated dbt_bench for $MINUTES minutes"
    while [ "$(date +%s)" -lt "$deadline" ]; do
        round=$((round + 1))
        if ! run_dbt >"$RUN_DIR/thermal-$round.log" 2>&1 || ! gate_log "$RUN_DIR/thermal-$round.log"; then
            refuse thermal_stability "round $round did not pass its own check"
            return 0
        fi
        mips=$(warm_mips "$RUN_DIR/thermal-$round.log")
        local state
        if [ -n "$sampler" ]; then
            state=$("$sampler" 1 2>/dev/null | tr '\n' ' ')
        else
            state=$(pmset -g therm 2>/dev/null | tr '\n' ' ')
        fi
        printf '%s %s %s\n' "$(date +%s)" "$mips" "$state" >>"$log"
    done
    local drift first last states
    drift=$(thermal_drift "$log")
    first=$(awk 'NR == 1 { print $2 }' "$log")
    last=$(awk 'END { print $2 }' "$log")
    states=$(sed -n 's/.*"thermal_state":"\([a-z]*\)".*/\1/p' "$log" | sort -u | tr '\n' ' ')
    [ -n "$states" ] || states="(pmset only)"
    report thermal_stability measured "$first -> $last MIPS ($drift%)" "$MINUTES min, $round rounds, thermal states: $states"
}

measure_row() {
    local id=$1 command=$2 units=$3 needs=$4
    case "$needs" in
    sudo | gpu | title)
        if [ "$DRY_RUN" = 1 ]; then
            report "$id" dry-run - "would be skipped: $(availability "$needs")"
        else
            report "$id" skipped - "$(availability "$needs")"
        fi
        return 0
        ;;
    esac
    case "$id" in
    cache_line) measure_platform "$id" "sysctl -n hw.cachelinesize" bytes ;;
    cpu_topology) measure_cpu_topology ;;
    cpu_brand) measure_platform "$id" "sysctl -n machdep.cpu.brand_string" text ;;
    memory_size) measure_platform "$id" "sysctl -n hw.memsize" bytes ;;
    gpu_cores) measure_gpu_cores ;;
    dbt_throughput) measure_dbt_throughput ;;
    pgo) measure_pgo ;;
    icache) measure_xctrace "$id" "CPU Counters" ;;
    branch_mispredict) measure_xctrace "$id" "CPU Counters" ;;
    cpu_stalls) measure_xctrace "$id" "CPU Counters" ;;
    mem_traffic) measure_xctrace "$id" "System Trace" ;;
    allocations) measure_xctrace "$id" "Allocations" ;;
    footprint) measure_footprint ;;
    thermal_stability) measure_thermal ;;
    *) report "$id" skipped - "no measurement implementation" ;;
    esac
}

# ---------------------------------------------------------------------------
# Self test: a failing workload must be refused, not reported.
# ---------------------------------------------------------------------------
self_test() {
    local dir=$RUN_DIR/self-test
    mkdir -p "$dir/stubs"
    cat >"$dir/stubs/cargo" <<'STUB'
#!/bin/sh
echo "stub cargo: simulated correctness failure" >&2
exit 1
STUB
    chmod +x "$dir/stubs/cargo"
    local log=$dir/child.log
    PATH="$dir/stubs:$PATH" "$SCRIPT" --group technique --label self-test --out "$dir/child" >"$log" 2>&1 || true
    if grep -q 'refused' "$log" && ! grep -q '| measured |' "$log"; then
        echo "self-test: PASS - a failing workload was refused and no row was reported as measured"
        return 0
    fi
    echo "self-test: FAIL - see $log" >&2
    tail -n 20 "$log" >&2 || true
    return 1
}

if [ "$SELF_TEST" = 1 ]; then
    self_test
    exit $?
fi

# ---------------------------------------------------------------------------
# Run the selected groups, then print the table.
# ---------------------------------------------------------------------------
case "$GROUP" in
all) GROUP_LIST="platform technique research power" ;;
*) GROUP_LIST=$GROUP ;;
esac

for group_name in $GROUP_LIST; do
    while IFS='|' read -r id group metric method command units needs gate; do
        [ "$group" = "$group_name" ] || continue
        measure_row "$id" "$command" "$units" "$needs"
    done < <(catalog)
done

print_results() {
    printf '| Metric | Method | Command | Units | Value | Status |\n'
    printf '| --- | --- | --- | --- | --- | --- |\n'
    while IFS='|' read -r id group metric method command units needs gate; do
        local line status=not-run value=-
        line=$(grep "^$id|" "$ROWS" | head -n 1 || true)
        if [ -n "$line" ]; then
            status=$(row_field "$line" 2)
            value=$(row_field "$line" 3)
        else
            case " $GROUP_LIST " in
            *" $group "*) ;;
            *) status=not-selected ;;
            esac
        fi
        printf '| %s | %s | `%s` | %s | %s | %s |\n' "$metric" "$method" "$command" "$units" "$value" "$status"
    done < <(catalog)
}

{
    echo
    echo "## Host"
    echo
    echo '```'
    cat "$RUN_DIR/host.txt"
    echo '```'
    echo
    echo "## Measurements"
    echo
    print_results
} | tee "$RUN_DIR/result.md"

echo
echo "profile: record written to $RUN_DIR/result.md"
if grep -q '| refused |' "$RUN_DIR/result.md"; then
    echo "profile: at least one row was refused by the correctness gate" >&2
fi
