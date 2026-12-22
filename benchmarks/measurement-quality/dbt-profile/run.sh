#!/bin/sh
# Collect repeated dbt_bench profile passes for the measurement-quality report.
#
# Usage:
#   DBT_BIN=/path/to/dbt_bench benchmarks/measurement-quality/dbt-profile/run.sh
#
# Environment:
#   DBT_BIN   dbt_bench executable (required)
#   ROUNDS    repetitions per setting (default 15)
#   WORKLOAD  benchmark workload (default frame-loop)
#   OUT       output directory (default artifacts/measurement-quality/dbt-profile)
#   SAMPLES   timed samples per process in the fast profile rounds (default 1)
#
# The profile pass is a separate instrumented execution after the timed
# samples, so a single timed sample per process is enough to compare the
# selection/translation/dispatch split, and costs much less on a loaded host.
set -eu

: "${DBT_BIN:?set DBT_BIN to the dbt_bench executable}"
ROUNDS=${ROUNDS:-15}
WORKLOAD=${WORKLOAD:-frame-loop}
OUT=${OUT:-artifacts/measurement-quality/dbt-profile}
SAMPLES=${SAMPLES:-1}

mkdir -p "$OUT"

run_one() {
    profile=$1
    samples=$2
    round=$3
    tag="$OUT/profile-$profile-samples-$samples-$round"
    /usr/bin/time -p env \
        XENORA_DBT_BENCH_WORKLOAD="$WORKLOAD" \
        XENORA_DBT_BENCH_SAMPLES="$samples" \
        XENORA_DBT_BENCH_WARMUP=0 \
        XENORA_DBT_BENCH_PROFILE="$profile" \
        XENORA_DBT_BENCH_JSON="$tag.json" \
        "$DBT_BIN" >"$tag.log" 2>"$tag.time"
}

round=1
while [ "$round" -le "$ROUNDS" ]; do
    run_one 0 "$SAMPLES" "$round"
    run_one 1 "$SAMPLES" "$round"
    round=$((round + 1))
done

# A few full-sample runs to show the timed medians do not move when the
# separate profile pass is enabled.
round=1
while [ "$round" -le 5 ]; do
    run_one 0 101 "$round"
    run_one 1 101 "$round"
    round=$((round + 1))
done

echo "wrote $OUT"
