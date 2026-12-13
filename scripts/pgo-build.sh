#!/bin/bash
# SPDX-License-Identifier: GPL-3.0-or-later
#
# Profile-guided optimization (PGO) build for the xenora binary
# (build-profile scout R4, recommendation 1). Instrumentation-based PGO
# was proven on dbt_bench alone (interpreter medians 22-39% shorter on
# held-out synthetic workloads; docs/performance/overdrive.md), but that
# training corpus omitted rendering, presentation and runtime services.
# This workflow trains on a broader corpus before optimizing the shipping
# CLI:
#
#   instrument  cargo build --release -p xenora --bin xenora plus the
#               dbt_bench, service_dispatch and mixed_workload benches,
#               all with -Cprofile-generate=<raw dir>, into the separate
#               target directory artifacts/pgo-target.
#   train       scripts/pgo-train.sh: dbt_bench (every workload),
#               service_dispatch, mixed_workload, `xenora run` over PE
#               fixtures with --wall-seconds bounds (plus one Metal
#               rendering run), and the synthetic fixture runs.
#   merge       rustc-sysroot llvm-profdata merges the .profraw files
#               into artifacts/pgo-profdata/merged.profdata.
#   use         cargo build --release -p xenora --bin xenora with
#               -Cprofile-use=<merged.profdata>, again into
#               artifacts/pgo-target/release/xenora.
#
# `all` (the default) runs the four phases in order. Building in
# artifacts/pgo-target instead of the default target/ is deliberate (the
# build-app.sh trap): a plain `cargo build --release` reuses
# target/release, so an instrumented or profile-use build there would
# contaminate every other build on the machine, and vice versa. No --target
# flag is passed: this script requires a native ARM64 host whose default
# Rust target already is aarch64-apple-darwin, so artifacts land directly
# in artifacts/pgo-target/release/ rather than under a per-triple subdir.
#
# AGENTS.md: never target-cpu=native anywhere in this workflow. Host
# binaries (and especially the distributed CLI) must stay on the portable
# aarch64-apple-darwin baseline for M1 through future generations, with
# runtime capability detection instead of a pinned CPU. This script passes
# no target-cpu flag, and refuses to run if RUSTFLAGS or
# CARGO_ENCODED_RUSTFLAGS already contains `target-cpu`.
#
# Cargo profile settings still apply. The workspace Cargo.toml sets
# [profile.release] lto = "fat" and codegen-units = 1; the bench profile
# inherits the release profile, so benches get the same values. This
# script does not override them: a user may override either build phase
# with CARGO_PROFILE_RELEASE_* (xenora) or CARGO_PROFILE_BENCH_* (benches)
# variables such as CARGO_PROFILE_RELEASE_LTO or
# CARGO_PROFILE_BENCH_CODEGEN_UNITS -- but any such override must be
# identical for the instrument and profile-use phases or the profile will
# not match the code being optimized. There is no such setting as
# CARGO_PROFILE_RELEASE_PGO (or CARGO_PROFILE_BENCH_PGO): profile-guided
# optimization is a rustc flag
# (-Cprofile-generate / -Cprofile-use, passed here through
# CARGO_ENCODED_RUSTFLAGS), not a Cargo profile key. A pre-existing
# -Cprofile-generate/-Cprofile-use in CARGO_ENCODED_RUSTFLAGS is refused
# for the same reason: exactly one PGO mode may be in effect per phase.
#
# Safe to re-run: stale .profraw files are cleared before training, the
# merge overwrites merged.profdata, and Cargo rebuilds into
# artifacts/pgo-target; nothing here touches target/release and the PGO
# target directory is never deleted. Expect full re-runs to be expensive
# (two fat-LTO builds at -j2); use the individual phases to resume.
#
# Environment overrides:
#   XENORA_PGO_TARGET_DIR     build dir (default artifacts/pgo-target)
#   XENORA_PGO_PROFILE_DIR    profile dir (default artifacts/pgo-profdata)
#   XENORA_PGO_JOBS           cargo jobs, -j (default 2)
#   XENORA_PGO_LLVM_PROFDATA  llvm-profdata binary (default: rustc sysroot)
#   XENORA_PGO_WALL_SECONDS, XENORA_PGO_SKIP, XENORA_PGO_PE_FIXTURES and
#   the other XENORA_PGO_* training knobs: see scripts/pgo-train.sh.
#   CARGO_PROFILE_RELEASE_*, CARGO_PROFILE_BENCH_*: pass-through Cargo
#   profile overrides (identical across phases); RUSTFLAGS is shadowed by
#   CARGO_ENCODED_RUSTFLAGS for this script's cargo invocations.

set -euo pipefail
cd "$(dirname "$0")/.."
root=$(pwd)

fail() { printf 'pgo-build: %s\n' "$*" >&2; exit 1; }
log() { printf 'pgo-build: %s\n' "$*"; }

# AGENTS.md guard: never build with target-cpu=native. See the header.
for _flags in "${RUSTFLAGS:-}" "${CARGO_ENCODED_RUSTFLAGS:-}"; do
    case "$_flags" in
        *target-cpu*)
            fail "refusing to run: target-cpu found in RUSTFLAGS/CARGO_ENCODED_RUSTFLAGS; AGENTS.md forbids target-cpu=native anywhere in this workflow"
            ;;
    esac
done
unset _flags

usage="usage: scripts/pgo-build.sh [all|instrument|train|merge|use|--help]"
case "${1:-all}" in
    -h|--help|help)
        [ "$#" -eq 1 ] || fail "$usage"
        cat <<'EOF'
usage: scripts/pgo-build.sh [all|instrument|train|merge|use|--help]

  all          instrument, train, merge, use (default)
  instrument   build xenora + training benches with -Cprofile-generate
               into artifacts/pgo-target
  train        run scripts/pgo-train.sh over the instrumented binaries
  merge        merge artifacts/pgo-profdata/raw/*.profraw with the
               rustc-sysroot llvm-profdata into merged.profdata
  use          rebuild xenora with -Cprofile-use into
               artifacts/pgo-target/release/xenora (never target/release)

See the header of this script for environment overrides and the
AGENTS.md rule against target-cpu=native.
EOF
        exit 0
        ;;
esac

[ "$(uname -s)" = Darwin ] || fail "macOS is required"
[ "$(uname -m)" = arm64 ] || fail "run from a native ARM64 shell on Apple Silicon"
[ "$(sysctl -n sysctl.proc_translated 2>/dev/null || echo 0)" = 0 ] ||
    fail "run from a native ARM64 shell, not through Rosetta 2"
for tool in cargo rustc; do
    command -v "$tool" >/dev/null || fail "$tool unavailable; install Rust for aarch64-apple-darwin and add it to PATH"
done
host_triple=$(rustc -vV | sed -n 's/^host: //p')
[ "$host_triple" = aarch64-apple-darwin ] ||
    fail "rustc host must be aarch64-apple-darwin (found ${host_triple:-unknown}); AGENTS.md requires native ARM64 host executables"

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
MERGED="$PROFILE_DIR/merged.profdata"

case "$TARGET_DIR/" in
    "$root/target/"*) fail "refusing XENORA_PGO_TARGET_DIR=$TARGET_DIR: PGO artifacts must not contaminate the default target/release" ;;
esac
[ "$TARGET_DIR" != "$PROFILE_DIR" ] || fail "XENORA_PGO_TARGET_DIR and XENORA_PGO_PROFILE_DIR must differ"

JOBS=${XENORA_PGO_JOBS:-2}
case "$JOBS" in
    ''|*[!0-9]*) fail "XENORA_PGO_JOBS must be a positive integer (got '$JOBS')" ;;
esac
[ "$JOBS" -gt 0 ] || fail "XENORA_PGO_JOBS must be a positive integer (got '$JOBS')"

if [ -n "${RUSTFLAGS:-}" ]; then
    printf 'pgo-build: warning: RUSTFLAGS is set; Cargo prefers CARGO_ENCODED_RUSTFLAGS, so it will be shadowed for this script'\''s cargo invocations\n' >&2
fi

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

instrument_phase() {
    local flags
    flags=$(compose_pgo_flag "-Cprofile-generate=$RAW_DIR")
    mkdir -p "$RAW_DIR"
    shopt -s nullglob
    rm -f "$RAW_DIR"/*.profraw
    log "instrumented xenora build: -Cprofile-generate=$RAW_DIR (target dir $TARGET_DIR)"
    CARGO_ENCODED_RUSTFLAGS="$flags" cargo build --locked -j "$JOBS" \
        --release -p xenora --bin xenora --target-dir "$TARGET_DIR"
    log "instrumented bench builds (dbt_bench / service_dispatch / mixed_workload)"
    CARGO_ENCODED_RUSTFLAGS="$flags" cargo bench --locked -j "$JOBS" \
        -p xenora-loader --bench dbt_bench --bench service_dispatch \
        --bench mixed_workload --no-run --target-dir "$TARGET_DIR"
}

train_phase() {
    "$root/scripts/pgo-train.sh"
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
    fail "llvm-profdata not found in the rustc sysroot ($sysroot) or PATH; install the llvm-tools component for this toolchain (rustup component add llvm-tools) or set XENORA_PGO_LLVM_PROFDATA"
}

merge_phase() {
    local profdata rustc_llvm prof_ver summary
    [ -d "$RAW_DIR" ] || fail "no profile raw dir at $RAW_DIR; run training first: scripts/pgo-build.sh train"
    shopt -s nullglob
    local profraw=("$RAW_DIR"/*.profraw)
    [ "${#profraw[@]}" -gt 0 ] || fail "no .profraw files in $RAW_DIR; run training first: scripts/pgo-build.sh train"
    profdata=$(find_llvm_profdata)
    rustc_llvm=$(rustc -vV | sed -n 's/^LLVM version: //p')
    prof_ver=$("$profdata" --version 2>&1 || true)
    case "$prof_ver" in
        *"$rustc_llvm"*) ;;
        *) printf 'pgo-build: warning: %s reports a different LLVM version than rustc (%s); profile format mismatch is likely\n' "$profdata" "${rustc_llvm:-unknown}" >&2 ;;
    esac
    mkdir -p "$PROFILE_DIR"
    log "merging ${#profraw[@]} .profraw file(s) with $profdata into $MERGED"
    "$profdata" merge --failure-mode=any -o "$MERGED" "${profraw[@]}"
    summary="$PROFILE_DIR/merged-summary.txt"
    "$profdata" show "$MERGED" > "$summary"
    head -n 5 "$summary"
    log "merged profile: $MERGED (full summary in $summary)"
}

use_phase() {
    local flags binary
    [ -f "$MERGED" ] || fail "no merged profile at $MERGED; run merge first: scripts/pgo-build.sh merge"
    flags=$(compose_pgo_flag "-Cprofile-use=$MERGED")
    log "profile-use xenora build: -Cprofile-use=$MERGED (target dir $TARGET_DIR)"
    CARGO_ENCODED_RUSTFLAGS="$flags" cargo build --locked -j "$JOBS" \
        --release -p xenora --bin xenora --target-dir "$TARGET_DIR"
    binary="$TARGET_DIR/release/xenora"
    [ -x "$binary" ] || fail "profile-use build did not produce $binary"
    log "profile-use binary: $binary (not target/release)"
    file "$binary"
    if command -v lipo >/dev/null 2>&1; then
        [ "$(lipo -archs "$binary")" = arm64 ] || fail "profile-use binary is not arm64-only: $binary"
    fi
}

[ "$#" -le 1 ] || fail "$usage"
case "${1:-all}" in
    all)
        instrument_phase
        train_phase
        merge_phase
        use_phase
        log "done: profile-use xenora at $TARGET_DIR/release/xenora; merged profile at $MERGED"
        ;;
    instrument) instrument_phase ;;
    train) train_phase ;;
    merge) merge_phase ;;
    use) use_phase ;;
    *) fail "$usage" ;;
esac
