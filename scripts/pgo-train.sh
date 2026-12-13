#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# PGO training corpus for Xenora (build-profile scout R4, recommendation 1).
#
# The earlier instrumentation-based PGO experiment (docs/performance/
# overdrive.md, "Profile-guided benchmark build") trained only on dbt_bench
# and showed interpreter medians about 22-39% shorter on held-out synthetic
# guest workloads, but its corpus omitted native rendering, presentation and
# runtime services. This script is the training half of the broader corpus:
#
#   1. dbt_bench        every workload (add-chain, branch-loop,
#                       call-return-loop, checked-memory, fp-loop,
#                       crypto-loop, indirect-call-loop, frame-loop)
#   2. service_dispatch guest-to-host service dispatch through the DBT
#   3. mixed_workload   CPU guest loop + native Metal compute dispatch
#   4. xenora run       PE fixtures as programs, --wall-seconds bounded,
#                       plus one --graphics-backend metal rendering run
#   5. synthetic        the embedded trusted-runner / runtime-services PE
#                       fixtures and `xenora demo` (RDNA2 fixtures on Metal)
#
# It expects instrumented binaries (built with -Cprofile-generate) under
# XENORA_PGO_TARGET_DIR. scripts/pgo-build.sh `instrument` builds them;
# running this script after the profile-use rebuild will not work, because
# the rebuilt binaries no longer write .profraw files.
#
# Each training run gets LLVM_PROFILE_FILE=$RAW_DIR/%m-%p.profraw (%m is the
# module hash, %p the pid, so repeat runs of one binary do not collide).
# Individual runs may fail -- a guest fixture can fault, hit its wall
# deadline (exit 124), or the host may have no Metal device for the mixed
# and demo runs -- without aborting the corpus: PGO training wants coverage,
# not a correctness gate, and one failed run must not discard the rest.
# Failures are counted and reported, and the script fails only if no
# .profraw file was produced at all (binaries not instrumented).
#
# Re-running is safe: stale .profraw files from a previous revision are
# removed from the raw directory at startup, so they cannot pollute a merge.
#
# Environment overrides (see scripts/pgo-build.sh for the full list):
#   XENORA_PGO_TARGET_DIR        instrumented_build dir (default artifacts/pgo-target)
#   XENORA_PGO_PROFILE_DIR       profile output dir (default artifacts/pgo-profdata)
#   XENORA_PGO_WALL_SECONDS      per-PE wall bound, 1..3600 (default 5)
#   XENORA_PGO_DBT_BENCH_SAMPLES dbt_bench samples per workload (default 31)
#   XENORA_PGO_DBT_BENCH_WARMUP  dbt_bench warmups per workload (default 5)
#   XENORA_PGO_MIXED_REPS        mixed_workload measured reps (default 11)
#   XENORA_PGO_MIXED_WARMUP      mixed_workload warmups (default 3)
#   XENORA_PGO_PE_FIXTURES       space-separated PE program fixtures
#   XENORA_PGO_SKIP              space/comma list: dbt service mixed pe synthetic
#   XENORA_PGO_XENORA_BIN, XENORA_PGO_DBT_BENCH_BIN,
#   XENORA_PGO_SERVICE_DISPATCH_BIN, XENORA_PGO_MIXED_WORKLOAD_BIN
#                                explicit training binary paths

set -euo pipefail
cd "$(dirname "$0")/.."
root=$(pwd)

fail() { printf 'pgo-train: %s\n' "$*" >&2; exit 1; }
log() { printf 'pgo-train: %s\n' "$*"; }

# AGENTS.md guard: never build with target-cpu=native. Host binaries must
# stay on the portable aarch64-apple-darwin baseline (M1 through future
# generations via runtime capability detection), so refuse any inherited
# rustflags that pin a CPU. This script itself passes no target-cpu flag.
for _flags in "${RUSTFLAGS:-}" "${CARGO_ENCODED_RUSTFLAGS:-}"; do
    case "$_flags" in
        *target-cpu*)
            fail "refusing to run: target-cpu found in RUSTFLAGS/CARGO_ENCODED_RUSTFLAGS; AGENTS.md forbids target-cpu=native anywhere in this workflow"
            ;;
    esac
done
unset _flags

usage="usage: scripts/pgo-train.sh [--help]"
case "${1:-}" in
    -h|--help|help) [ "$#" -eq 1 ] || fail "$usage"; cat <<'EOF'
usage: scripts/pgo-train.sh [--help]

Run the PGO training corpus over instrumented binaries built by
scripts/pgo-build.sh instrument. Writes .profraw files to
artifacts/pgo-profdata/raw/ (override with XENORA_PGO_PROFILE_DIR).
See the header of this script for the corpus and environment overrides.
EOF
        exit 0 ;;
    '') ;;
    *) fail "$usage" ;;
esac

[ "$(uname -s)" = Darwin ] || fail "macOS is required"
[ "$(uname -m)" = arm64 ] || fail "run from a native ARM64 shell on Apple Silicon"
[ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 0 ] ||
    fail "run from a native ARM64 shell, not through Rosetta 2"

absolutize() {
    case "$1" in
        /*) printf '%s' "$1" ;;
        *) printf '%s/%s' "$root" "$1" ;;
    esac
}

TARGET_DIR=$(absolutize "${XENORA_PGO_TARGET_DIR:-artifacts/pgo-target}")
TARGET_DIR=${TARGET_DIR%/}
PROFILE_DIR=$(absolutize "${XENORA_PGO_PROFILE_DIR:-artifacts/pgo-profdata}")
PROFILE_DIR=${PROFILE_DIR%/}
RAW_DIR="$PROFILE_DIR/raw"

# The raw directory is wiped of *.profraw at startup; refuse dangerous
# values before touching it. The PGO target directory must be separate
# from the default target/ so a PGO build can never contaminate
# target/release (the build-app.sh trap: it reuses cargo's release dir).
case "$RAW_DIR" in
    ''|/|.|..) fail "unsafe XENORA_PGO_PROFILE_DIR: $PROFILE_DIR" ;;
esac
case "$TARGET_DIR/" in
    "$root/target/"*) fail "refusing XENORA_PGO_TARGET_DIR=$TARGET_DIR: PGO artifacts must not contaminate the default target/release" ;;
esac
[ "$TARGET_DIR" != "$PROFILE_DIR" ] || fail "XENORA_PGO_TARGET_DIR and XENORA_PGO_PROFILE_DIR must differ"

positive_int() {
    case "$2" in
        ''|*[!0-9]*) fail "$1 must be a positive integer (got '$2')" ;;
    esac
    [ "$2" -gt 0 ] || fail "$1 must be a positive integer (got '$2')"
}

WALL_SECONDS=${XENORA_PGO_WALL_SECONDS:-5}
positive_int XENORA_PGO_WALL_SECONDS "$WALL_SECONDS"
[ "$WALL_SECONDS" -le 3600 ] || fail "XENORA_PGO_WALL_SECONDS must be in 1..=3600 (the xenora run limit)"

DBT_BENCH_SAMPLES=${XENORA_PGO_DBT_BENCH_SAMPLES:-31}
DBT_BENCH_WARMUP=${XENORA_PGO_DBT_BENCH_WARMUP:-5}
MIXED_REPS=${XENORA_PGO_MIXED_REPS:-11}
MIXED_WARMUP=${XENORA_PGO_MIXED_WARMUP:-3}
positive_int XENORA_PGO_DBT_BENCH_SAMPLES "$DBT_BENCH_SAMPLES"
positive_int XENORA_PGO_DBT_BENCH_WARMUP "$DBT_BENCH_WARMUP"
positive_int XENORA_PGO_MIXED_REPS "$MIXED_REPS"
positive_int XENORA_PGO_MIXED_WARMUP "$MIXED_WARMUP"

is_skipped() {
    case " ${XENORA_PGO_SKIP:-} " in *" $1 "*) return 0 ;; esac
    case ",${XENORA_PGO_SKIP:-}," in *",$1,"*) return 0 ;; esac
    return 1
}

training_ok=0
training_failed=0

run_step() {
    local label=$1
    shift
    log "training: $label"
    if "$@"; then
        training_ok=$((training_ok + 1))
    else
        local rc=$?
        training_failed=$((training_failed + 1))
        printf 'pgo-train: warning: training run failed (%s): %s\n' "$rc" "$label" >&2
    fi
}

# Newest executable deps/<name>-<hash> produced by the instrumented build.
# An explicit XENORA_PGO_*_BIN override wins; paths containing spaces are
# not supported for the auto-detected form.
find_bench_bin() {
    local name=$1 override=$2 deps="$TARGET_DIR/release/deps"
    local best= best_m=0 m= f
    if [ -n "$override" ]; then
        [ -x "$override" ] || fail "$name override is not executable: $override"
        printf '%s\n' "$override"
        return 0
    fi
    [ -d "$deps" ] || fail "no bench binaries under $deps; run: scripts/pgo-build.sh instrument"
    for f in "$deps/$name"-*; do
        [ -f "$f" ] && [ -x "$f" ] || continue
        case "$f" in
            *.d|*.rlib|*.rmeta|*.so|*.dylib|*.pdb|*.exp|*.lib) continue ;;
        esac
        m=$(stat -f %m "$f")
        if [ "$m" -ge "$best_m" ]; then
            best_m=$m
            best=$f
        fi
    done
    [ -n "$best" ] || fail "no instrumented $name binary under $deps; run: scripts/pgo-build.sh instrument"
    printf '%s\n' "$best"
}

xenora_bin() {
    local bin=${XENORA_PGO_XENORA_BIN:-"$TARGET_DIR/release/xenora"}
    [ -x "$bin" ] || fail "no instrumented xenora binary at $bin; run: scripts/pgo-build.sh instrument"
    printf '%s\n' "$bin"
}

mkdir -p "$RAW_DIR"
shopt -s nullglob
rm -f "$RAW_DIR"/*.profraw
log "writing profiles to $RAW_DIR (stale .profraw files removed)"
log "training binaries under $TARGET_DIR"

PROFILE_ENV="LLVM_PROFILE_FILE=$RAW_DIR/%m-%p.profraw"

if is_skipped dbt; then
    log "skipping dbt_bench (XENORA_PGO_SKIP)"
else
    dbt_bin=$(find_bench_bin dbt_bench "${XENORA_PGO_DBT_BENCH_BIN:-}")
    for workload in add-chain branch-loop call-return-loop checked-memory \
                    fp-loop crypto-loop indirect-call-loop frame-loop; do
        run_step "dbt_bench/$workload" env "$PROFILE_ENV" \
            XENORA_DBT_BENCH_WORKLOAD="$workload" \
            XENORA_DBT_BENCH_SAMPLES="$DBT_BENCH_SAMPLES" \
            XENORA_DBT_BENCH_WARMUP="$DBT_BENCH_WARMUP" \
            "$dbt_bin"
    done
fi

if is_skipped service; then
    log "skipping service_dispatch (XENORA_PGO_SKIP)"
else
    service_bin=$(find_bench_bin service_dispatch "${XENORA_PGO_SERVICE_DISPATCH_BIN:-}")
    run_step "service_dispatch" env "$PROFILE_ENV" "$service_bin"
fi

if is_skipped mixed; then
    log "skipping mixed_workload (XENORA_PGO_SKIP)"
else
    mixed_bin=$(find_bench_bin mixed_workload "${XENORA_PGO_MIXED_WORKLOAD_BIN:-}")
    run_step "mixed_workload" env "$PROFILE_ENV" \
        MTL_DEBUG_LAYER="${MTL_DEBUG_LAYER:-0}" \
        MTL_SHADER_VALIDATION="${MTL_SHADER_VALIDATION:-0}" \
        "$mixed_bin" --reps "$MIXED_REPS" --warmup "$MIXED_WARMUP"
fi

if is_skipped pe; then
    log "skipping xenora run PE fixtures (XENORA_PGO_SKIP)"
else
    bin=$(xenora_bin)
    # Intentional word splitting: XENORA_PGO_PE_FIXTURES is a
    # space-separated list; fixture paths must not contain spaces.
    # shellcheck disable=SC2086
    for pe in ${XENORA_PGO_PE_FIXTURES:-fixtures/pe/xtre-startup.exe fixtures/pe/local-memory/local-memory.exe fixtures/pe/acceptance-bench/service-calls.exe fixtures/pe/acceptance-bench/local-calls.exe fixtures/pe/delay-imports.exe}; do
        case "$pe" in
            /*) pe_path=$pe ;;
            *) pe_path="$root/$pe" ;;
        esac
        if [ ! -f "$pe_path" ]; then
            printf 'pgo-train: warning: PE fixture not found, skipping: %s\n' "$pe" >&2
            continue
        fi
        run_step "xenora run $pe" env "$PROFILE_ENV" \
            "$bin" run --pe "$pe_path" --experimental --wall-seconds "$WALL_SECONDS"
    done
    # Rendering coverage the dbt-only corpus omitted: the Phoenix D3D12
    # present fixture through the native Metal backend, wall-bounded.
    render_fixture="$root/fixtures/pe/phoenix-d3d12-dxgi-present.exe"
    if [ -f "$render_fixture" ]; then
        run_step "xenora run phoenix-d3d12-dxgi-present (metal)" env "$PROFILE_ENV" \
            "$bin" run --pe "$render_fixture" --experimental \
            --graphics-backend metal --wall-seconds "$WALL_SECONDS"
    fi
fi

if is_skipped synthetic; then
    log "skipping synthetic fixtures (XENORA_PGO_SKIP)"
else
    bin=$(xenora_bin)
    # Embedded synthetic PE fixtures. No --wall-seconds here: the CLI
    # rejects it for embedded fixtures (they run under their own step
    # limit and internal 15 second wall limit instead).
    for fixture in trusted-runner runtime-services; do
        fixture_path="$root/fixtures/pe/$fixture.exe"
        if [ -f "$fixture_path" ]; then
            run_step "xenora run synthetic/$fixture" env "$PROFILE_ENV" \
                "$bin" run --pe "$fixture_path" --experimental
        fi
    done
    # RDNA2 synthetic fixtures through the shader compiler on native Metal.
    run_step "xenora demo (synthetic RDNA2 fixtures)" env "$PROFILE_ENV" "$bin" demo
fi

profraw=("$RAW_DIR"/*.profraw)
log "done: $training_ok training run(s) succeeded, $training_failed failed, ${#profraw[@]} .profraw file(s) in $RAW_DIR"
[ "${#profraw[@]}" -gt 0 ] ||
    fail "no .profraw files produced: binaries under $TARGET_DIR are not instrumented (run scripts/pgo-build.sh instrument) or training ran after the profile-use rebuild"
if [ "$training_failed" -gt 0 ]; then
    printf 'pgo-train: warning: %s training run(s) failed; profile data from the rest is still usable\n' "$training_failed" >&2
fi
