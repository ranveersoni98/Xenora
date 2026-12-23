#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Reproducible, per-target PGO profile for dbt_bench, plus a paired
# before/after measurement (new file; this script does not change any Cargo
# profile or the committed release settings).
#
# Why a separate script: scripts/pgo-build.sh + scripts/pgo-train.sh build and
# train the whole shipping CLI (PE fixtures, service dispatch, Metal rendering)
# in one shared profile directory. That is the right corpus for a shipping
# profile, but it is heavy, it mixes targets in one directory, and it stops
# before measuring. This script does the narrow, repeatable loop:
#
#   instrument  build the dbt_bench benchmark with -Cprofile-generate
#   train       run a training corpus of dbt_bench workloads
#   merge       merge the .profraw files with llvm-profdata
#   use         rebuild dbt_bench with -Cprofile-use
#   measure     run the uninstrumented baseline and the profile-use binary
#               in alternating pairs and report paired medians
#   all         the five phases in order (the default)
#
# Layout (all under an ignored artifacts/ directory, keyed by target triple):
#
#   artifacts/pgo/<triple>/raw/*.profraw          training profiles
#   artifacts/pgo/<triple>/merged.profdata        merged profile
#   artifacts/pgo/<triple>/merged-summary.txt     llvm-profdata show output
#   artifacts/pgo/<triple>/target-{baseline,instrument,use}/<triple>/release
#   artifacts/pgo/<triple>/measure/*.json         raw dbt_bench JSON exports
#   artifacts/pgo/<triple>/measure/summary.md     paired before/after table
#   artifacts/pgo/<triple>/logs/                  per-phase logs
#
# Per-target profile directories matter: LLVM profile data is tied to the
# exact target triple, code layout and source revision it was produced from.
# Reusing one directory across triples (or across revisions) silently mixes
# incompatible data; llvm-profdata and rustc only warn, and mismatched
# profiles produce worse code than no profile. Each triple gets its own
# directory and each phase clears stale .profraw files first.
#
# The flags that matter for the final link:
#   * PGO flags are rustc codegen flags, not Cargo profile keys. There is no
#     CARGO_PROFILE_*_PGO. They are passed through CARGO_ENCODED_RUSTFLAGS so
#     they apply to every rustc invocation, including the final link.
#   * With the workspace's fat LTO (Cargo.toml [profile.release]), the profile
#     is consumed during the LTO link, not only during per-crate codegen. If
#     -Cprofile-use is present for codegen but absent from the link
#     invocation, the profile is ignored or rustc reports missing profile
#     data. Setting the flag in CARGO_ENCODED_RUSTFLAGS covers both.
#   * -Cprofile-generate likewise has to be on the link so the profiling
#     runtime is linked into the executable.
#   * Use absolute paths for the profile directory. rustc resolves a relative
#     profile path per invocation and Cargo runs the final link from a
#     different working directory than the codegen units.
#   * llvm-profdata must come from the same LLVM version as rustc
#     (rustc -vV, "LLVM version:"). The script checks this and warns.
#   * No target-cpu flag is ever passed (AGENTS.md: portable
#     aarch64-apple-darwin baseline, runtime capability detection).
#
# Environment overrides:
#   XENORA_PGO_TARGET            target triple (default: rustc host)
#   XENORA_PGO_ROOT             output root (default artifacts/pgo)
#   XENORA_PGO_TRAIN_WORKLOADS   training corpus, space/comma separated
#                               (default "add-chain frame-loop checked-memory")
#   XENORA_PGO_EVAL_WORKLOADS    measured workloads
#                               (default "branch-loop fp-loop crypto-loop")
#   XENORA_PGO_TRAIN_SAMPLES    samples per training run (default 31)
#   XENORA_PGO_TRAIN_WARMUP     warmups per training run (default 5)
#   XENORA_PGO_SAMPLES          samples per measured run (default 201)
#   XENORA_PGO_WARMUP           warmups per measured run (default 10)
#   XENORA_PGO_ROUNDS           alternating baseline/PGO pairs (default 3)
#   XENORA_PGO_LINKING          dbt_bench linking mode (default on)
#   XENORA_PGO_JOBS             cargo -j (default 2)
#   XENORA_PGO_LLVM_PROFDATA    llvm-profdata binary (default: rustc sysroot,
#                               then PATH)
#
# The measured workloads default to a held-out split: they are not in the
# training corpus, so the reported change is generalization, not in-sample
# fit. Override both lists to train and evaluate on the same workloads, and
# label the result in-sample in the summary.
#
# This script never writes to target/ and never edits Cargo.toml. It does not
# enable PGO in the committed release profile; see the accompanying report for
# that recommendation.

set -euo pipefail
cd "$(dirname "$0")/.."
root=$(pwd)

fail() { printf 'pgo-dbt: %s\n' "$*" >&2; exit 1; }
log() { printf 'pgo-dbt: %s\n' "$*"; }
warn() { printf 'pgo-dbt: warning: %s\n' "$*" >&2; }

usage="usage: scripts/pgo-dbt.sh [all|instrument|train|merge|use|measure|--help]"
case "${1:-all}" in
    -h|--help|help)
        [ "$#" -eq 1 ] || fail "$usage"
        cat <<'EOF'
usage: scripts/pgo-dbt.sh [all|instrument|train|merge|use|measure|--help]

  all          instrument, train, merge, use, measure (default)
  instrument   build dbt_bench with -Cprofile-generate into per-target dirs
  train        run the training corpus over the instrumented binary
  merge        merge raw/*.profraw into merged.profdata
  use          rebuild dbt_bench with -Cprofile-use
  measure      paired baseline-vs-PGO run and summary table

All outputs go to artifacts/pgo/<target-triple>/. See the script header for
environment overrides. This script does not change the release profile.
EOF
        exit 0
        ;;
esac

# AGENTS.md: never target-cpu=native. Host binaries stay on the portable
# aarch64-apple-darwin baseline for M1 through future generations.
for _flags in "${RUSTFLAGS:-}" "${CARGO_ENCODED_RUSTFLAGS:-}"; do
    case "$_flags" in
        *target-cpu*)
            fail "refusing to run: target-cpu found in RUSTFLAGS/CARGO_ENCODED_RUSTFLAGS; AGENTS.md forbids target-cpu=native anywhere in this workflow"
            ;;
    esac
done
unset _flags

[ "$(uname -s)" = Darwin ] || fail "macOS is required"
[ "$(uname -m)" = arm64 ] || fail "run from a native ARM64 shell on Apple Silicon"
[ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 0 ] ||
    fail "run from a native ARM64 shell, not through Rosetta 2"
for tool in cargo rustc python3; do
    command -v "$tool" >/dev/null || fail "$tool unavailable; install Rust for aarch64-apple-darwin and add it to PATH"
done

host_triple=$(rustc -vV | sed -n 's/^host: //p')
[ "$host_triple" = aarch64-apple-darwin ] ||
    fail "rustc host must be aarch64-apple-darwin (found ${host_triple:-unknown}); AGENTS.md requires native ARM64 host executables"

TARGET=${XENORA_PGO_TARGET:-$host_triple}
case "$TARGET" in
    ''|*/*|*..*|*' '*) fail "XENORA_PGO_TARGET must be a target triple (got '$TARGET')" ;;
esac

absolutize() {
    case "$1" in
        /*) printf '%s' "$1" ;;
        *) printf '%s/%s' "$root" "$1" ;;
    esac
}

PGO_ROOT=$(absolutize "${XENORA_PGO_ROOT:-artifacts/pgo}")
PGO_ROOT=${PGO_ROOT%/}
PROFILE_DIR="$PGO_ROOT/$TARGET"
RAW_DIR="$PROFILE_DIR/raw"
MERGED="$PROFILE_DIR/merged.profdata"
SUMMARY="$PROFILE_DIR/merged-summary.txt"
MEASURE_DIR="$PROFILE_DIR/measure"
LOG_DIR="$PROFILE_DIR/logs"
BASELINE_TARGET="$PROFILE_DIR/target-baseline"
INSTRUMENT_TARGET="$PROFILE_DIR/target-instrument"
USE_TARGET="$PROFILE_DIR/target-use"

case "$PGO_ROOT/" in
    "$root/target/"*) fail "refusing XENORA_PGO_ROOT=$PGO_ROOT: PGO artifacts must not contaminate the default target/" ;;
esac

JOBS=${XENORA_PGO_JOBS:-2}
case "$JOBS" in
    ''|*[!0-9]*) fail "XENORA_PGO_JOBS must be a positive integer (got '$JOBS')" ;;
esac
[ "$JOBS" -gt 0 ] || fail "XENORA_PGO_JOBS must be a positive integer (got '$JOBS')"

TRAIN_SAMPLES=${XENORA_PGO_TRAIN_SAMPLES:-31}
TRAIN_WARMUP=${XENORA_PGO_TRAIN_WARMUP:-5}
SAMPLES=${XENORA_PGO_SAMPLES:-201}
WARMUP=${XENORA_PGO_WARMUP:-10}
ROUNDS=${XENORA_PGO_ROUNDS:-3}
for _pair in "XENORA_PGO_TRAIN_SAMPLES:$TRAIN_SAMPLES" \
             "XENORA_PGO_TRAIN_WARMUP:$TRAIN_WARMUP" \
             "XENORA_PGO_SAMPLES:$SAMPLES" \
             "XENORA_PGO_WARMUP:$WARMUP" \
             "XENORA_PGO_ROUNDS:$ROUNDS"; do
    _name=${_pair%%:*}
    _value=${_pair#*:}
    case "$_value" in
        ''|*[!0-9]*) fail "$_name must be a positive integer (got '$_value')" ;;
    esac
    [ "$_value" -gt 0 ] || fail "$_name must be a positive integer (got '$_value')"
done
unset _pair _name _value

LINKING=${XENORA_PGO_LINKING:-on}
case "$LINKING" in
    on|off|native) ;;
    *) fail "XENORA_PGO_LINKING must be on, off or native (got '$LINKING')" ;;
esac

KNOWN_WORKLOADS="add-chain branch-loop call-return-loop checked-memory fp-loop crypto-loop indirect-call-loop frame-loop"

normalize_list() {
    printf '%s' "$1" | tr ',' ' '
}

validate_workloads() {
    local label=$1 list=$2 w known
    [ -n "$(printf '%s' "$list" | tr -d ' ')" ] || fail "$label is empty"
    for w in $list; do
        known=0
        for k in $KNOWN_WORKLOADS; do
            [ "$w" = "$k" ] && known=1 && break
        done
        [ "$known" -eq 1 ] || fail "unknown workload '$w' in $label (known: $KNOWN_WORKLOADS)"
    done
}

TRAIN_WORKLOADS=$(normalize_list "${XENORA_PGO_TRAIN_WORKLOADS:-add-chain frame-loop checked-memory}")
EVAL_WORKLOADS=$(normalize_list "${XENORA_PGO_EVAL_WORKLOADS:-branch-loop fp-loop crypto-loop}")
validate_workloads XENORA_PGO_TRAIN_WORKLOADS "$TRAIN_WORKLOADS"
validate_workloads XENORA_PGO_EVAL_WORKLOADS "$EVAL_WORKLOADS"

# Append one -Cprofile-* flag to any user CARGO_ENCODED_RUSTFLAGS (the
# encoded separator is \037), refusing a second PGO mode.
compose_pgo_flag() {
    local existing=${CARGO_ENCODED_RUSTFLAGS:-}
    case "$existing" in
        *profile-generate*|*profile-use*)
            fail "CARGO_ENCODED_RUSTFLAGS already contains a PGO flag; unset it and let this script set -Cprofile-generate/-Cprofile-use"
            ;;
    esac
    if [ -n "$existing" ]; then
        printf '%s\037%s' "$existing" "$1"
    else
        printf '%s' "$1"
    fi
}

if [ -n "${RUSTFLAGS:-}" ]; then
    warn "RUSTFLAGS is set; Cargo prefers CARGO_ENCODED_RUSTFLAGS, so it will be shadowed for this script's cargo invocations"
fi

# Build dbt_bench into one target directory with the given encoded rustflags.
# --target is passed explicitly so artifacts land under
# <target-dir>/<triple>/release regardless of the host default.
#
# dbt_bench sets harness = false, so Cargo does not place it in release/deps:
# the executable is reported as a compiler-artifact message and currently
# lives under release/build/xenora-loader-<hash>/out/. Reading the path from
# the JSON messages (rather than globbing) keeps this working if that layout
# changes.
build_bench() {
    local target_dir=$1 flags=$2 label=$3
    local json="$LOG_DIR/$3.json" err="$LOG_DIR/$3.err" rc=0
    mkdir -p "$LOG_DIR"
    log "building dbt_bench ($label) into $target_dir"
    if [ -n "$flags" ]; then
        CARGO_ENCODED_RUSTFLAGS="$flags" cargo bench --locked -j "$JOBS" \
            --target "$TARGET" -p xenora-loader --bench dbt_bench --no-run \
            --message-format=json --target-dir "$target_dir" \
            >"$json" 2>"$err" || rc=$?
    else
        cargo bench --locked -j "$JOBS" \
            --target "$TARGET" -p xenora-loader --bench dbt_bench --no-run \
            --message-format=json --target-dir "$target_dir" \
            >"$json" 2>"$err" || rc=$?
    fi
    if [ "$rc" -ne 0 ]; then
        tail -n 40 "$err" >&2
        fail "$label build failed (log: $err)"
    fi
    rm -f "$target_dir/dbt_bench.bin"
    python3 - "$json" "$target_dir/dbt_bench.bin" <<'PY'
import json, sys
out = None
for line in open(sys.argv[1], encoding="utf-8", errors="replace"):
    try:
        message = json.loads(line)
    except json.JSONDecodeError:
        continue
    target = message.get("target") or {}
    if (message.get("reason") == "compiler-artifact"
            and target.get("name") == "dbt_bench"
            and message.get("executable")):
        out = message["executable"]
if out:
    with open(sys.argv[2], "w", encoding="utf-8") as handle:
        handle.write(out + "\n")
PY
    [ -s "$target_dir/dbt_bench.bin" ] ||
        fail "$label build reported no dbt_bench executable (see $json)"
}

# Path of the dbt_bench executable recorded by the matching build phase.
bench_bin() {
    local target_dir=$1
    [ -s "$target_dir/dbt_bench.bin" ] ||
        fail "no recorded dbt_bench executable under $target_dir; run the matching build phase first"
    cat "$target_dir/dbt_bench.bin"
}

find_llvm_profdata() {
    local sysroot cand host
    if [ -n "${XENORA_PGO_LLVM_PROFDATA:-}" ]; then
        [ -x "$XENORA_PGO_LLVM_PROFDATA" ] || fail "XENORA_PGO_LLVM_PROFDATA is not executable: $XENORA_PGO_LLVM_PROFDATA"
        printf '%s\n' "$XENORA_PGO_LLVM_PROFDATA"
        return 0
    fi
    sysroot=$(rustc --print sysroot) || fail "could not determine the rustc sysroot"
    host=$(rustc -vV | sed -n 's/^host: //p')
    for cand in "$sysroot/lib/rustlib/$host/bin/llvm-profdata" "$sysroot/bin/llvm-profdata"; do
        if [ -x "$cand" ]; then
            printf '%s\n' "$cand"
            return 0
        fi
    done
    if command -v llvm-profdata >/dev/null 2>&1; then
        command -v llvm-profdata
        return 0
    fi
    fail "llvm-profdata not found in the rustc sysroot ($sysroot) or PATH; install the llvm-tools component (rustup component add llvm-tools) or set XENORA_PGO_LLVM_PROFDATA"
}

require_run_host() {
    [ "$TARGET" = "$host_triple" ] ||
        fail "target $TARGET differs from host $host_triple; profile data can be built for another triple but training and measurement must run on that target"
}

instrument_phase() {
    local flags
    mkdir -p "$RAW_DIR" "$PROFILE_DIR"
    shopt -s nullglob
    rm -f "$RAW_DIR"/*.profraw
    shopt -u nullglob
    flags=$(compose_pgo_flag "-Cprofile-generate=$RAW_DIR")
    build_bench "$INSTRUMENT_TARGET" "$flags" instrument
    log "instrumented dbt_bench: $(bench_bin "$INSTRUMENT_TARGET")"
}

train_phase() {
    require_run_host
    local bin profraw_count w
    bin=$(bench_bin "$INSTRUMENT_TARGET")
    mkdir -p "$RAW_DIR" "$LOG_DIR"
    shopt -s nullglob
    rm -f "$RAW_DIR"/*.profraw
    shopt -u nullglob
    log "training corpus: $TRAIN_WORKLOADS (${TRAIN_SAMPLES} samples, ${TRAIN_WARMUP} warmups each)"
    for w in $TRAIN_WORKLOADS; do
        log "training: dbt_bench/$w"
        if ! env LLVM_PROFILE_FILE="$RAW_DIR/%m-%p.profraw" \
            XENORA_DBT_BENCH_WORKLOAD="$w" \
            XENORA_DBT_BENCH_SAMPLES="$TRAIN_SAMPLES" \
            XENORA_DBT_BENCH_WARMUP="$TRAIN_WARMUP" \
            XENORA_DBT_BENCH_LINKING="$LINKING" \
            "$bin" >"$LOG_DIR/train-$w.log" 2>&1; then
            warn "training run failed for $w (log: $LOG_DIR/train-$w.log); continuing for coverage"
        fi
    done
    shopt -s nullglob
    local profraw=("$RAW_DIR"/*.profraw)
    shopt -u nullglob
    profraw_count=${#profraw[@]}
    [ "$profraw_count" -gt 0 ] ||
        fail "no .profraw files produced: dbt_bench under $INSTRUMENT_TARGET is not instrumented (run: scripts/pgo-dbt.sh instrument)"
    log "training done: $profraw_count .profraw file(s) in $RAW_DIR"
}

merge_phase() {
    local profdata rustc_llvm prof_ver
    shopt -s nullglob
    local profraw=("$RAW_DIR"/*.profraw)
    shopt -u nullglob
    [ "${#profraw[@]}" -gt 0 ] || fail "no .profraw files in $RAW_DIR; run training first: scripts/pgo-dbt.sh train"
    profdata=$(find_llvm_profdata)
    rustc_llvm=$(rustc -vV | sed -n 's/^LLVM version: //p')
    prof_ver=$("$profdata" --version 2>&1 || true)
    case "$prof_ver" in
        *"$rustc_llvm"*) ;;
        *) warn "$profdata reports a different LLVM version than rustc (${rustc_llvm:-unknown}): $prof_ver; profile format mismatch is likely" ;;
    esac
    log "merging ${#profraw[@]} .profraw file(s) with $profdata"
    "$profdata" merge --failure-mode=any -o "$MERGED" "${profraw[@]}"
    "$profdata" show "$MERGED" >"$SUMMARY"
    head -n 5 "$SUMMARY"
    log "merged profile: $MERGED (summary: $SUMMARY)"
}

use_phase() {
    local flags
    [ -f "$MERGED" ] || fail "no merged profile at $MERGED; run merge first: scripts/pgo-dbt.sh merge"
    flags=$(compose_pgo_flag "-Cprofile-use=$MERGED")
    build_bench "$USE_TARGET" "$flags" use
    log "profile-use dbt_bench: $(bench_bin "$USE_TARGET")"
}

baseline_phase() {
    # The baseline must be PGO-free, or the before/after comparison is
    # meaningless. compose_pgo_flag enforces this for the PGO phases; check
    # the inherited flags here because this phase passes them through.
    case "${CARGO_ENCODED_RUSTFLAGS:-}" in
        *profile-generate*|*profile-use*)
            fail "CARGO_ENCODED_RUSTFLAGS contains a PGO flag; unset it before building the baseline"
            ;;
    esac
    build_bench "$BASELINE_TARGET" "${CARGO_ENCODED_RUSTFLAGS:-}" baseline
    log "baseline dbt_bench: $(bench_bin "$BASELINE_TARGET")"
}

# One measured run, exporting JSON.
run_one() {
    local bin=$1 workload=$2 arm=$3 round=$4 out="$MEASURE_DIR/$2-$3-$4.json"
    env XENORA_DBT_BENCH_WORKLOAD="$workload" \
        XENORA_DBT_BENCH_SAMPLES="$SAMPLES" \
        XENORA_DBT_BENCH_WARMUP="$WARMUP" \
        XENORA_DBT_BENCH_LINKING="$LINKING" \
        XENORA_DBT_BENCH_BUILD_LABEL="$arm" \
        XENORA_DBT_BENCH_JSON="$out" \
        "$bin" >"$LOG_DIR/measure-$workload-$arm-$round.log" 2>&1 ||
        { tail -n 20 "$LOG_DIR/measure-$workload-$arm-$round.log" >&2; fail "measured run failed: $workload $arm round $round"; }
}

measure_phase() {
    require_run_host
    local baseline_bin pgo_bin w r order
    baseline_bin=$(bench_bin "$BASELINE_TARGET")
    pgo_bin=$(bench_bin "$USE_TARGET")
    mkdir -p "$MEASURE_DIR" "$LOG_DIR"
    rm -f "$MEASURE_DIR"/*.json "$MEASURE_DIR/summary.md" "$MEASURE_DIR/summary.tsv"
    {
        printf 'host_triple: %s\n' "$host_triple"
        printf 'rustc: %s\n' "$(rustc --version)"
        # Metadata only: a missing llvm-profdata must not abort a measurement
        # that does not need it (merge does require it).
        printf 'llvm_profdata: %s\n' "$(find_llvm_profdata 2>/dev/null || printf 'not found')"
        printf 'linking: %s samples: %s warmup: %s rounds: %s\n' "$LINKING" "$SAMPLES" "$WARMUP" "$ROUNDS"
        printf 'train workloads: %s\n' "$TRAIN_WORKLOADS"
        printf 'eval workloads: %s\n' "$EVAL_WORKLOADS"
        printf 'baseline binary: %s (%s bytes, sha256 %s)\n' "$baseline_bin" "$(stat -f %z "$baseline_bin")" "$(shasum -a 256 "$baseline_bin" | cut -d' ' -f1)"
        printf 'pgo binary:      %s (%s bytes, sha256 %s)\n' "$pgo_bin" "$(stat -f %z "$pgo_bin")" "$(shasum -a 256 "$pgo_bin" | cut -d' ' -f1)"
        printf 'load average at start: %s\n' "$(uptime | sed 's/.*load averages: //')"
    } >"$PROFILE_DIR/host.txt"
    log "measuring: $EVAL_WORKLOADS (${SAMPLES} samples, ${WARMUP} warmups, $ROUNDS alternating pairs)"
    for w in $EVAL_WORKLOADS; do
        for r in $(seq 1 "$ROUNDS"); do
            # Alternate the order each round so drift does not favor one arm.
            if [ $((r % 2)) -eq 1 ]; then order="baseline pgo"; else order="pgo baseline"; fi
            for arm in $order; do
                if [ "$arm" = baseline ]; then
                    run_one "$baseline_bin" "$w" baseline "$r"
                else
                    run_one "$pgo_bin" "$w" pgo "$r"
                fi
            done
        done
    done
    printf 'load average at end: %s\n' "$(uptime | sed 's/.*load averages: //')" >>"$PROFILE_DIR/host.txt"

    python3 - "$MEASURE_DIR" "$PROFILE_DIR/host.txt" <<'PY'
import json, pathlib, statistics, sys

measure = pathlib.Path(sys.argv[1])
series = [("interpreter", "Interpreter"), ("cold_dbt", "Cold DBT"), ("warm_dbt", "Warm DBT")]
workloads = sorted({p.name.rsplit("-", 2)[0] for p in measure.glob("*-*-*.json")})
rows = []
for w in workloads:
    for key, label in series:
        deltas, bases, pgos = [], [], []
        for r in range(1, 1000):
            b = measure / f"{w}-baseline-{r}.json"
            p = measure / f"{w}-pgo-{r}.json"
            if not (b.exists() and p.exists()):
                break
            bj = json.loads(b.read_text())["timings"][key]["median_ns"]
            pj = json.loads(p.read_text())["timings"][key]["median_ns"]
            bases.append(bj)
            pgos.append(pj)
            deltas.append((pj - bj) / bj * 100.0 if bj else float("nan"))
        if not deltas:
            continue
        rows.append((w, label,
                     statistics.median(bases) / 1e6,
                     statistics.median(pgos) / 1e6,
                     statistics.median(deltas),
                     min(deltas), max(deltas), len(deltas)))

lines = ["# PGO before/after (paired, alternating order)", "",
         "Negative change means the profile-use binary is faster. Each row is the",
         "median of per-pair changes over the listed number of alternating pairs.", "",
         "| Workload | Series | Baseline median (ms) | PGO median (ms) | Median change | Min | Max | Pairs |",
         "| --- | --- | ---: | ---: | ---: | ---: | ---: | ---: |"]
for w, label, b, p, d, lo, hi, n in rows:
    lines.append(f"| {w} | {label} | {b:.3f} | {p:.3f} | {d:+.2f}% | {lo:+.2f}% | {hi:+.2f}% | {n} |")
text = "\n".join(lines) + "\n"
(measure / "summary.md").write_text(text)
(measure / "summary.tsv").write_text(
    "workload\tseries\tbaseline_median_ns\tpgo_median_ns\tmedian_change_pct\tmin_pct\tmax_pct\tpairs\n" +
    "".join(f"{w}\t{l}\t{b*1e6:.0f}\t{p*1e6:.0f}\t{d:.4f}\t{lo:.4f}\t{hi:.4f}\t{n}\n"
            for w, l, b, p, d, lo, hi, n in rows))
print(text)
PY
    log "measurement summary: $MEASURE_DIR/summary.md"
}

[ "$#" -le 1 ] || fail "$usage"
case "${1:-all}" in
    all)
        instrument_phase
        train_phase
        merge_phase
        use_phase
        baseline_phase
        measure_phase
        log "done: profile $MERGED; summary $MEASURE_DIR/summary.md"
        ;;
    instrument) instrument_phase ;;
    train) train_phase ;;
    merge) merge_phase ;;
    use) use_phase ;;
    measure)
        baseline_phase
        measure_phase
        ;;
    *) fail "$usage" ;;
esac
