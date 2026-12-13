#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# fps-proof.sh -- verify sustained 30 fps for 10 uninterrupted minutes
# on a Xenora title run (the guest is locked to 30 fps, so each
# one-second [fps] bucket should present ~30 frames).
#
# Live mode launches the title launcher detached (default
# artifacts/phoenix-v81-launch-watch.sh, or the first positional
# argument), tails the log it tees to, then kills the run (unless
# --keep) and judges the collected log.
#
# PASS requires ALL of the following, from log evidence only:
#   - at least --required-seconds (default 600) eligible [fps] buckets
#     with consecutive bucket indices (no missing seconds)
#   - every eligible bucket presented >= --min-presented (default 29)
#   - every eligible bucket max_gap_ms <= --max-gap-ms (default 40)
#   - at least one varied_pixels=true line
#   - a BinkOpen line, or bink_open_calls > 0, or boot_flow=movie|root
# The flushed "final" bucket is partial by construction and is
# reported separately, never counted toward the criteria. Use
# --exclude-first-bucket to drop the first (warmup) bucket.
#
# Threshold rationale (evidence, not loosened): in the wr9 log
# (buckets 262-343) every max_gap_ms is either <=35.303 or >=66.2
# (clusters 66.2-68.737 and 99.561-100.323; none between 40 and 60),
# presented+empty_ticks+dropped=30 in 77/82 buckets, no bucket ever
# presented=31, and all 19 presented<29 buckets have empty_ticks>0
# or dropped>0 (e.g. bucket=265 presented=28 empty_ticks=2
# max_gap_ms=99.569; bucket=271 presented=29 empty_ticks=0
# max_gap_ms=67.174 between 30-presented neighbours). At the pinned
# 30 Hz link, 66/100 ms spans 2/3 frame intervals and an empty tick
# is a tick with no frame presented, so these are real missed
# presents, not 1-second bucket-boundary quantization (which would
# conserve the count via a compensating neighbouring 31). The
# defaults therefore stay 29/40; the report's miss_evidence line
# distinguishes corroborated misses from uncorroborated shortfalls.
#
# Exit codes: 0 = PASS, 1 = FAIL (proof criteria not met),
# 2 = usage or infrastructure error (no verdict possible).

set -u

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT=$(dirname -- "$SCRIPT_DIR")
case "$0" in
    /*) SCRIPT_PATH=$0 ;;
    *) SCRIPT_PATH=$PWD/$0 ;;
esac

MODE=live
LAUNCHER=
LOGFILE=
ANALYZE_FILE=
KEEP=0
ALLOW_CONCURRENT=0
REQUIRED_SECONDS=600
MIN_PRESENTED=29
MAX_GAP_MS=40
EXCLUDE_FIRST=0
TIMEOUT_SECONDS=
POLL_INTERVAL=5
LAUNCHER_PID=
LAUNCHER_LOG=
START_EPOCH=

usage() {
    cat <<'EOF'
Usage:
  scripts/fps-proof.sh [options] [launcher]
  scripts/fps-proof.sh --exclude-first-bucket [--keep] [launcher]

  launcher        Title launcher script (default:
                  artifacts/phoenix-v81-launch-watch.sh), run detached
                  with zsh. It must create/truncate the log at startup.

Options:
  --launcher F    Launcher script (same as the positional argument)
  --log F         Run log to tail (default:
                  artifacts/phoenix-v81/current-watch.log)
  --keep          Do not kill the run when the window completes
  --exclude-first-bucket
                  Exclude the first [fps] bucket (warmup) from criteria
  --exclude-first-buckets N
                  Exclude the first N buckets instead of 1
  --required-seconds N   Eligible buckets required (default 600)
  --min-presented N      Minimum presented per bucket (default 29)
  --max-gap-ms X         Maximum allowed max_gap_ms (default 40)
  --timeout N     Live wall-clock budget in seconds
                  (default: required_seconds + 900)
  --poll-interval N      Log poll interval in seconds (default 5)
  --allow-concurrent     Launch even if a xenora run appears live
  --tail-existing        Do not launch; tail --log until the window fills
  --analyze F     Judge an existing log file (no launch, no kill)
  --stdin         Judge log lines from stdin (no launch, no kill)
  --self-test     Synthetic-log tests of the parser and verdicts
  -h, --help      This text

Exit codes: 0 PASS, 1 FAIL (criteria not met), 2 usage/infra error.
EOF
}

is_nonneg_int() {
    case "$1" in
        ''|*[!0-9]*) return 1 ;;
        *) return 0 ;;
    esac
}

is_pos_int() {
    is_nonneg_int "$1" && [ "$1" -gt 0 ]
}

is_number() {
    case "$1" in
        ''|*[!0-9.]*|*.*.*) return 1 ;;
        .) return 1 ;;
        *) return 0 ;;
    esac
}

resolve_path() {
    # $1 path -> absolute: as-is if absolute, cwd-relative if it exists
    # there, otherwise repo-root-relative.
    case "$1" in
        /*) printf '%s\n' "$1" ;;
        *)
            if [ -e "$PWD/$1" ]; then
                printf '%s/%s\n' "$PWD" "$1"
            else
                printf '%s/%s\n' "$ROOT" "$1"
            fi
            ;;
    esac
}

file_mtime() {
    stat -f %m "$1" 2>/dev/null || stat -c %Y "$1" 2>/dev/null
}

count_nonfinal_buckets() {
    awk 'index($0, "[fps]") && index($0, "bucket=") && !index($0, "final bucket=") { c++ }
         END { print c + 0 }' "$1" 2>/dev/null
}

collect_descendants() {
    for child in $(pgrep -P "$1" 2>/dev/null); do
        printf '%s\n' "$child"
        collect_descendants "$child"
    done
}

kill_tree() {
    [ -n "${1:-}" ] || return 0
    kill -0 "$1" 2>/dev/null || return 0
    descendants=$(collect_descendants "$1")
    for pid in $descendants; do
        kill -TERM "$pid" 2>/dev/null || true
    done
    kill -TERM "$1" 2>/dev/null || true
    tries=0
    while [ "$tries" -lt 5 ]; do
        alive=0
        for pid in $descendants "$1"; do
            if kill -0 "$pid" 2>/dev/null; then alive=1; fi
        done
        [ "$alive" = 0 ] && break
        tries=$((tries + 1))
        sleep 1
    done
    for pid in $descendants "$1"; do
        if kill -0 "$pid" 2>/dev/null; then
            kill -KILL "$pid" 2>/dev/null || true
        fi
    done
    wait "$1" 2>/dev/null || true
}

live_pids() {
    # PIDs of a possibly live run, excluding this script.
    for pattern in 'phoenix-v81-launch-watch' 'target/release/xenora run'; do
        for pid in $(pgrep -f "$pattern" 2>/dev/null); do
            if [ "$pid" != "$$" ]; then printf '%s\n' "$pid"; fi
        done
    done
}

on_signal() {
    printf '\nfps-proof: interrupted; stopping the run.\n' >&2
    if [ "$KEEP" != 1 ]; then kill_tree "$LAUNCHER_PID"; fi
    exit 130
}

# --- Analyzer -------------------------------------------------------------
# Reads a log on stdin, prints the report, exits 0 (PASS) or 1 (FAIL).
# Thresholds come from the globals REQUIRED_SECONDS, MIN_PRESENTED,
# MAX_GAP_MS, EXCLUDE_FIRST; $1 is a source label for the report.
analyze_stream() {
    awk -v required="$REQUIRED_SECONDS" \
        -v min_presented="$MIN_PRESENTED" \
        -v max_gap_allowed="$MAX_GAP_MS" \
        -v exclude_first="$EXCLUDE_FIRST" \
        -v source_label="${1:-stream}" '
function val_after(s, key,    p, r) {
    p = index(s, key)
    if (p == 0) return ""
    r = substr(s, p + length(key))
    sub(/[ \t].*$/, "", r)
    return r
}
function is_uint(s) { return (s ~ /^[0-9]+$/) }
function is_float(s) { return (s ~ /^[0-9]+$/) || (s ~ /^[0-9]+\.[0-9]+$/) }
function ns_to_ms(s) {
    if (is_uint(s)) return sprintf("%.3f", s / 1000000)
    if (s == "") return "n/a"
    return s
}
BEGIN {
    total_nonfinal = 0; eligible = 0
    idx_gaps = 0; idx_gap_example = ""
    min_presented_seen = -1; max_gap_seen = -1
    total_presented = 0; total_dropped = 0
    total_empty = 0; total_budget = 0; na_buckets = 0
    bad_presented_count = 0; bad_presented_example = ""
    bad_gap_count = 0; bad_gap_example = ""
    short_evidence = 0; short_clean = 0
    gap_evidence = 0; gap_clean = 0
    gap_2tick = 0; gap_3tick = 0; gap_over_3tick = 0
    final_seen = 0; final_bucket = -1; final_presented = -1
    final_gap = -1; final_dropped = 0
    excl_count = 0; excl_first_bucket = -1; excl_first_presented = -1; excl_first_gap = -1
    varied_true = 0; binkopen_lines = 0; bink_calls_max = 0
    boot_movie_root = 0
    milestone_seen = 0; milestone_last = -1; milestone_max = -1
    og_seen = 0; og_glass = ""; og_never = ""; og_last = ""; og_min = ""; og_max = ""; og_pct = ""
    max_minute = 0
}
{
    line = $0

    if (index(line, "[fps]") > 0 && index(line, "bucket=") > 0) {
        braw = val_after(line, "bucket=")
        praw = val_after(line, "presented=")
        graw = val_after(line, "max_gap_ms=")
        draw = val_after(line, "dropped=")
        eraw = val_after(line, "empty_ticks=")
        braw2 = val_after(line, "budget_missed=")
        pnum = is_uint(praw) ? praw + 0 : -1
        gnum = is_float(graw) ? graw + 0 : -1
        dnum = is_uint(draw) ? draw + 0 : 0
        if (draw == "na" || eraw == "na" || braw2 == "na") na_buckets++
        if (index(line, "final bucket=") > 0) {
            final_seen = 1
            final_bucket = is_uint(braw) ? braw + 0 : -1
            final_presented = pnum
            final_gap = gnum
            final_dropped = dnum
        } else {
            total_nonfinal++
            bidx = is_uint(braw) ? braw + 0 : -1
            if (total_nonfinal == 1) first_idx = bidx
            if (total_nonfinal > 1 && bidx != prev_idx + 1) {
                idx_gaps++
                if (idx_gap_example == "") \
                    idx_gap_example = sprintf("bucket %d -> %d", prev_idx, bidx)
            }
            prev_idx = bidx; last_idx = bidx
            if (total_nonfinal <= exclude_first) {
                excl_count++
                if (excl_count == 1) {
                    excl_first_bucket = bidx
                    excl_first_presented = pnum
                    excl_first_gap = gnum
                }
            } else {
                eligible++
                total_presented += (pnum > 0 ? pnum : 0)
                total_dropped += dnum
                if (is_uint(eraw)) total_empty += eraw + 0
                if (is_uint(braw2)) total_budget += braw2 + 0
                if (min_presented_seen < 0 || pnum < min_presented_seen) \
                    min_presented_seen = pnum
                if (gnum > max_gap_seen) max_gap_seen = gnum
                minute = int((eligible - 1) / 60) + 1
                per_min_buckets[minute]++
                per_min_presented[minute] += (pnum > 0 ? pnum : 0)
                if (minute > max_minute) max_minute = minute
                miss_evidence = ((is_uint(eraw) && eraw + 0 > 0) || dnum > 0) ? 1 : 0
                if (pnum < min_presented) {
                    bad_presented_count++
                    if (miss_evidence) short_evidence++; else short_clean++
                    if (bad_presented_example == "") \
                        bad_presented_example = \
                            sprintf("bucket=%d presented=%s empty_ticks=%s dropped=%s", bidx, praw, eraw, draw)
                }
                if (gnum > max_gap_allowed) {
                    bad_gap_count++
                    if (miss_evidence) gap_evidence++; else gap_clean++
                    if (bad_gap_example == "") \
                        bad_gap_example = \
                            sprintf("bucket=%d max_gap_ms=%s empty_ticks=%s dropped=%s", bidx, graw, eraw, draw)
                }
                if (gnum >= 60 && gnum < 85) gap_2tick++
                else if (gnum >= 85 && gnum < 115) gap_3tick++
                else if (gnum >= 115) gap_over_3tick++
            }
        }
    }

    if (index(line, "varied_pixels=true") > 0) varied_true++
    if (index(line, "BinkOpen") > 0) binkopen_lines++

    if (index(line, "bink_open_calls=") > 0) {
        craw = val_after(line, " bink_open_calls=")
        if (craw == "") craw = val_after(line, "bink_open_calls=")
        if (is_uint(craw) && craw + 0 > bink_calls_max) bink_calls_max = craw + 0
    }
    if (index(line, "boot_flow=") > 0) {
        bflow = val_after(line, "boot_flow=")
        if (bflow == "movie" || bflow == "root") boot_movie_root++
    }
    if (index(line, "milestone") > 0 && index(line, " presents=") > 0) {
        mraw = val_after(line, " presents=")
        if (is_uint(mraw)) {
            milestone_seen = 1
            milestone_last = mraw + 0
            if (mraw + 0 > milestone_max) milestone_max = mraw + 0
        }
    }
    if (index(line, "on-glass:") > 0) {
        og_seen = 1
        og_glass = val_after(line, "frames_presented_on_glass=")
        og_never = val_after(line, "frames_never_presented=")
        og_last = val_after(line, "last_present_delta_ns=")
        og_min = val_after(line, "min_present_delta_ns=")
        og_max = val_after(line, "max_present_delta_ns=")
        pct_at = index(line, "recent_p50_p95_p99_ns=")
        if (pct_at > 0) {
            og_pct = substr(line, pct_at + length("recent_p50_p95_p99_ns="))
            sub(/[ \t]+$/, "", og_pct)
        }
    }
}
END {
    fails = 0
    print "=== fps-proof report ==="
    print "source: " source_label
    printf "thresholds: required_seconds=%d min_presented_per_bucket=%d max_gap_ms<=%s exclude_first=%d\n", \
        required, min_presented, max_gap_allowed, exclude_first
    printf "buckets: total_nonfinal=%d eligible=%d excluded_first=%d\n", \
        total_nonfinal, eligible, excl_count
    if (excl_count > 0) \
        printf "excluded warmup: count=%d first bucket=%d presented=%d max_gap_ms=%.3f\n", \
            excl_count, excl_first_bucket, excl_first_presented, excl_first_gap
    if (final_seen) \
        printf "final_partial_bucket: bucket=%d presented=%d max_gap_ms=%.3f dropped=%d (reported only; partial flush, excluded from criteria)\n", \
            final_bucket, final_presented, final_gap, final_dropped
    else \
        print "final_partial_bucket: none"
    if (total_nonfinal > 0) \
        printf "bucket_index: first=%d last=%d consecutive=%s discontinuities=%d%s\n", \
            first_idx, last_idx, (idx_gaps == 0 ? "yes" : "no"), idx_gaps, \
            (idx_gap_example != "" ? " first=" idx_gap_example : "")
    else \
        print "bucket_index: no [fps] buckets found"

    print "per-minute presented (eligible buckets grouped in order, 60 per minute):"
    if (max_minute == 0) {
        print "  (none)"
    } else {
        for (m = 1; m <= max_minute; m++) \
            printf "  minute %d: buckets=%d presented=%d\n", \
                m, per_min_buckets[m] + 0, per_min_presented[m] + 0
    }

    printf "presented: eligible_total=%d min_per_bucket=", total_presented
    if (min_presented_seen < 0) printf "n/a"
    else printf "%d", min_presented_seen
    printf " threshold>=%d bad_buckets=%d%s\n", min_presented, bad_presented_count, \
        (bad_presented_example != "" ? " first=" bad_presented_example : "")

    printf "max_gap_ms: eligible_max="
    if (max_gap_seen < 0) printf "n/a"
    else printf "%.3f", max_gap_seen
    printf " threshold<=%s bad_buckets=%d%s\n", max_gap_allowed, bad_gap_count, \
        (bad_gap_example != "" ? " first=" bad_gap_example : "")

    printf "dropped (superseded, eligible): total=%d empty_ticks_total=%d budget_missed_total=%d na_buckets=%d\n", \
        total_dropped, total_empty, total_budget, na_buckets

    printf "miss_evidence: presented_below_%d with_empty_or_dropped=%d without=%d; gap_above_%s with_empty_or_dropped=%d without=%d; gap_bands_ms 60_to_85=%d 85_to_115=%d over_115=%d (at locked 30Hz: ~2, ~3, >3 frame intervals)\n", \
        min_presented, short_evidence, short_clean, max_gap_allowed, gap_evidence, gap_clean, \
        gap_2tick, gap_3tick, gap_over_3tick

    bink_evidence = (binkopen_lines > 0 || bink_calls_max > 0) ? "yes" : "no"
    printf "milestone: seen=%d presents_last=%d presents_max=%d bink_open_calls_max=%d bink_open_lines=%d\n", \
        milestone_seen, milestone_last, milestone_max, bink_calls_max, binkopen_lines
    printf "evidence: varied_pixels_true=%d boot_flow_movie_root=%d bink_open=%s\n", \
        varied_true, boot_movie_root, bink_evidence

    if (og_seen) \
        printf "on-glass (last): frames_presented_on_glass=%s frames_never_presented=%s last_present_delta_ms=%s min_present_delta_ms=%s max_present_delta_ms=%s recent_p50_p95_p99_ns=%s\n", \
            og_glass, og_never, ns_to_ms(og_last), ns_to_ms(og_min), \
            ns_to_ms(og_max), (og_pct != "" ? og_pct : "n/a")
    else \
        print "on-glass: not present in log (n/a)"

    print "checks:"
    if (eligible < required) {
        printf "  FAIL: duration: eligible buckets %d < required %d\n", eligible, required
        fails++
    } else {
        printf "  ok: duration: eligible buckets %d >= required %d\n", eligible, required
    }
    if (idx_gaps > 0) {
        printf "  FAIL: bucket_index: %d discontinuity(ies), first at %s (missing or repeated seconds)\n", \
            idx_gaps, idx_gap_example
        fails++
    } else if (total_nonfinal > 0) {
        print "  ok: bucket_index: consecutive, no missing seconds"
    }
    if (bad_presented_count > 0) {
        printf "  FAIL: presented: %d bucket(s) below %d (first: %s)\n", \
            bad_presented_count, min_presented, bad_presented_example
        fails++
    } else if (eligible > 0) {
        printf "  ok: presented: every eligible bucket >= %d\n", min_presented
    }
    if (bad_gap_count > 0) {
        printf "  FAIL: max_gap_ms: %d bucket(s) above %s (first: %s)\n", \
            bad_gap_count, max_gap_allowed, bad_gap_example
        fails++
    } else if (eligible > 0) {
        printf "  ok: max_gap_ms: every eligible bucket <= %s\n", max_gap_allowed
    }
    if (varied_true == 0) {
        print "  FAIL: varied_pixels: no varied_pixels=true line observed"
        fails++
    } else {
        printf "  ok: varied_pixels: %d varied_pixels=true line(s)\n", varied_true
    }
    if (bink_evidence != "yes" && boot_movie_root == 0) {
        print "  FAIL: bink/boot: no BinkOpen line, no bink_open_calls>0, and no boot_flow=movie|root observed"
        fails++
    } else {
        printf "  ok: bink/boot: bink_open=%s boot_flow_movie_root=%d\n", \
            bink_evidence, boot_movie_root
    }

    if (bad_presented_count > 0 || bad_gap_count > 0) \
        print "note: empty_ticks>0 means a display-link tick fired with no frame to present; a >=60ms gap at locked 30Hz spans >=2 frame intervals. Bucket-boundary quantization would conserve presented counts via a compensating neighbour, so corroborated buckets above are missed presents, not quantization (see header rationale)."

    if (fails == 0) {
        print "RESULT: PASS - sustained 30fps proof criteria met on log evidence"
        exit 0
    }
    printf "RESULT: FAIL - proof criteria not met (%d failing check(s))\n", fails
    exit 1
}'
}

# --- Self-test --------------------------------------------------------------
gen_selftest_log() {
    # $1 variant: pass | fail | short | warmup
    awk -v variant="$1" 'BEGIN {
        print "[fps] telemetry on mode=display-link hud_properties=present mtl_hud_env=true xenora_hud_env=true maximum_drawable_count=3 display_sync=true presents_with_transaction=false next_drawable_timeout=true"
        print "[phoenix-cix] milestone phase=boot presents=100 pipelines_created=50 pipelines_after_first_present=40 draws=900 storage_completed=10 storage_failed=0 jobs_outstanding=3 bink_open_calls=2"
        print "[bink] BinkOpen audio track_id=0 rate=48000Hz channels=2 max_decoded_bytes=0 flags=0x0"
        print "[PHOENIX-V36.8-FRAME-CONTENT] hash=0123456789abcdef varied_pixels=true draws=123"
        print "[phoenix-cix] heartbeat=42 quit_byte=0 jobs_outstanding=3 splash_open=0 boot_flow=root streaming_starved=0"
        n = (variant == "short") ? 599 : (variant == "warmup" ? 601 : 600)
        for (i = 0; i < n; i++) {
            p = 30; g = "33.333"
            if (variant == "warmup" && i == 0) { p = 0; g = "999.000" }
            if (variant == "fail" && i == 300) { p = 28 }
            if (variant == "fail" && i == 301) { g = "55.000" }
            printf "[fps] bucket=%d presented=%d dropped=1 empty_ticks=0 budget_missed=0 max_gap_ms=%s mode=display-link\n", i, p, g
        }
        printf "[fps] final bucket=%d presented=12 dropped=0 empty_ticks=0 budget_missed=0 max_gap_ms=20.000 mode=display-link\n", n
        print "[phoenix-cix] milestone phase=run presents=18000 pipelines_created=50 pipelines_after_first_present=40 draws=9999 storage_completed=10 storage_failed=0 jobs_outstanding=3 bink_open_calls=3"
        print "window presentation on-glass: frames_presented_on_glass=17940 frames_never_presented=3 last_present_delta_ns=33333333 min_present_delta_ns=32000000 max_present_delta_ns=35500000 recent_p50_p95_p99_ns=[33000000, 34000000, 35000000]"
    }'
}

ST_TMP=
ST_CASES=0
ST_FAILED=0

st_check() {
    # $1 name, $2 variant, $3 exclude_first, $4 expected PASS|FAIL,
    # remaining args: literal substrings that must appear in the report.
    st_name=$1; st_variant=$2; st_exclude=$3; st_expected=$4; shift 4
    ST_CASES=$((ST_CASES + 1))
    st_out=$ST_TMP/$st_name.out
    EXCLUDE_FIRST=$st_exclude
    gen_selftest_log "$st_variant" | analyze_stream "self-test:$st_variant" >"$st_out"
    st_rc=$?
    EXCLUDE_FIRST=0
    st_ok=1
    if [ "$st_expected" = PASS ]; then
        [ "$st_rc" = 0 ] || st_ok=0
        grep -Fq 'RESULT: PASS' "$st_out" || st_ok=0
    else
        [ "$st_rc" = 1 ] || st_ok=0
        grep -Fq 'RESULT: FAIL' "$st_out" || st_ok=0
    fi
    for st_pattern in "$@"; do
        grep -Fq "$st_pattern" "$st_out" || st_ok=0
    done
    if [ "$st_ok" = 1 ]; then
        printf 'self-test case %s: expected %s, got %s -- ok\n' \
            "$st_name" "$st_expected" "$st_expected"
    else
        ST_FAILED=$((ST_FAILED + 1))
        printf 'self-test case %s: FAILED (expected %s, analyzer rc=%s)\n' \
            "$st_name" "$st_expected" "$st_rc" >&2
        sed 's/^/    /' "$st_out" >&2
    fi
}

run_self_test() {
    REQUIRED_SECONDS=600; MIN_PRESENTED=29; MAX_GAP_MS=40; EXCLUDE_FIRST=0
    ST_TMP=$(mktemp -d "${TMPDIR:-/tmp}/fps-proof-selftest.XXXXXX") || return 2

    st_check pass pass 0 PASS \
        'eligible=600' 'minute 10:' 'presents_max=18000' \
        'dropped (superseded, eligible): total=600' \
        'min_present_delta_ms=32.000' 'max_present_delta_ms=35.500' \
        'varied_pixels_true=1' 'boot_flow_movie_root=1' 'bink_open=yes'
    st_check fail fail 0 FAIL \
        'bucket=300 presented=28' 'bucket=301 max_gap_ms=55.000'
    st_check short short 0 FAIL \
        'eligible buckets 599 < required 600'
    st_check warmup-strict warmup 0 FAIL \
        'bucket=0 presented=0' 'bucket=0 max_gap_ms=999.000'
    st_check warmup-excluded warmup 1 PASS \
        'excluded_first=1' 'eligible=600' 'excluded warmup:'

    # End-to-end mode plumbing: --stdin accepts a clean log, --analyze
    # rejects the mutant. Neither launches anything.
    gen_selftest_log pass >"$ST_TMP/pass.log"
    gen_selftest_log fail >"$ST_TMP/fail.log"

    ST_CASES=$((ST_CASES + 1))
    if sh "$SCRIPT_PATH" --stdin <"$ST_TMP/pass.log" >"$ST_TMP/stdin.out" 2>"$ST_TMP/stdin.err" \
        && grep -Fq 'RESULT: PASS' "$ST_TMP/stdin.out"; then
        printf 'self-test case stdin-mode: expected PASS, got PASS -- ok\n'
    else
        ST_FAILED=$((ST_FAILED + 1))
        printf 'self-test case stdin-mode: FAILED\n' >&2
        sed 's/^/    /' "$ST_TMP/stdin.out" "$ST_TMP/stdin.err" >&2
    fi

    ST_CASES=$((ST_CASES + 1))
    sh "$SCRIPT_PATH" --analyze "$ST_TMP/fail.log" >"$ST_TMP/analyze.out" 2>"$ST_TMP/analyze.err"
    st_rc=$?
    if [ "$st_rc" = 1 ] && grep -Fq 'RESULT: FAIL' "$ST_TMP/analyze.out"; then
        printf 'self-test case analyze-mode: expected FAIL, got FAIL -- ok\n'
    else
        ST_FAILED=$((ST_FAILED + 1))
        printf 'self-test case analyze-mode: FAILED (rc=%s)\n' "$st_rc" >&2
        sed 's/^/    /' "$ST_TMP/analyze.out" "$ST_TMP/analyze.err" >&2
    fi

    rm -rf "$ST_TMP"
    ST_TMP=
    if [ "$ST_FAILED" = 0 ]; then
        printf 'self-test: %d/%d cases passed\n' "$ST_CASES" "$ST_CASES"
        return 0
    fi
    printf 'self-test: %d of %d cases FAILED\n' "$ST_FAILED" "$ST_CASES" >&2
    return 1
}

# --- Argument parsing ---------------------------------------------------------
while [ $# -gt 0 ]; do
    case "$1" in
        --self-test) MODE=selftest; shift ;;
        --stdin) MODE=stdin; shift ;;
        --analyze)
            MODE=analyze; shift
            [ $# -gt 0 ] || { echo 'fps-proof: --analyze needs a file' >&2; exit 2; }
            ANALYZE_FILE=$1; shift ;;
        --analyze=*) MODE=analyze; ANALYZE_FILE=${1#*=}; shift ;;
        --tail-existing|--attach) MODE=tail; shift ;;
        --keep) KEEP=1; shift ;;
        --allow-concurrent) ALLOW_CONCURRENT=1; shift ;;
        --exclude-first-bucket|--skip-first-bucket|--warmup-bucket|--exclude-warmup-bucket)
            EXCLUDE_FIRST=1; shift ;;
        --exclude-first-buckets)
            shift; [ $# -gt 0 ] || { echo 'fps-proof: --exclude-first-buckets needs N' >&2; exit 2; }
            EXCLUDE_FIRST=$1; shift ;;
        --exclude-first-buckets=*) EXCLUDE_FIRST=${1#*=}; shift ;;
        --launcher)
            shift; [ $# -gt 0 ] || { echo 'fps-proof: --launcher needs a file' >&2; exit 2; }
            LAUNCHER=$1; shift ;;
        --launcher=*) LAUNCHER=${1#*=}; shift ;;
        --log)
            shift; [ $# -gt 0 ] || { echo 'fps-proof: --log needs a file' >&2; exit 2; }
            LOGFILE=$1; shift ;;
        --log=*) LOGFILE=${1#*=}; shift ;;
        --required-seconds|--seconds|--duration)
            shift; [ $# -gt 0 ] || { echo 'fps-proof: --required-seconds needs N' >&2; exit 2; }
            REQUIRED_SECONDS=$1; shift ;;
        --required-seconds=*|--seconds=*|--duration=*) REQUIRED_SECONDS=${1#*=}; shift ;;
        --min-presented)
            shift; [ $# -gt 0 ] || { echo 'fps-proof: --min-presented needs N' >&2; exit 2; }
            MIN_PRESENTED=$1; shift ;;
        --min-presented=*) MIN_PRESENTED=${1#*=}; shift ;;
        --max-gap-ms)
            shift; [ $# -gt 0 ] || { echo 'fps-proof: --max-gap-ms needs X' >&2; exit 2; }
            MAX_GAP_MS=$1; shift ;;
        --max-gap-ms=*) MAX_GAP_MS=${1#*=}; shift ;;
        --timeout)
            shift; [ $# -gt 0 ] || { echo 'fps-proof: --timeout needs N' >&2; exit 2; }
            TIMEOUT_SECONDS=$1; shift ;;
        --timeout=*) TIMEOUT_SECONDS=${1#*=}; shift ;;
        --poll-interval)
            shift; [ $# -gt 0 ] || { echo 'fps-proof: --poll-interval needs N' >&2; exit 2; }
            POLL_INTERVAL=$1; shift ;;
        --poll-interval=*) POLL_INTERVAL=${1#*=}; shift ;;
        -h|--help) usage; exit 0 ;;
        --)
            shift
            while [ $# -gt 0 ]; do
                if [ -z "$LAUNCHER" ]; then LAUNCHER=$1
                else echo "fps-proof: unexpected argument: $1" >&2; exit 2; fi
                shift
            done ;;
        -*)
            echo "fps-proof: unknown option: $1" >&2
            usage >&2
            exit 2 ;;
        *)
            if [ "$MODE" = analyze ] && [ -z "$ANALYZE_FILE" ]; then
                ANALYZE_FILE=$1
            elif [ -z "$LAUNCHER" ]; then
                LAUNCHER=$1
            else
                echo "fps-proof: unexpected argument: $1" >&2
                exit 2
            fi
            shift ;;
    esac
done

is_pos_int "$REQUIRED_SECONDS" || { echo "fps-proof: --required-seconds must be a positive integer: $REQUIRED_SECONDS" >&2; exit 2; }
is_nonneg_int "$MIN_PRESENTED" || { echo "fps-proof: --min-presented must be a non-negative integer: $MIN_PRESENTED" >&2; exit 2; }
is_nonneg_int "$EXCLUDE_FIRST" || { echo "fps-proof: --exclude-first-buckets must be a non-negative integer: $EXCLUDE_FIRST" >&2; exit 2; }
is_number "$MAX_GAP_MS" || { echo "fps-proof: --max-gap-ms must be a number: $MAX_GAP_MS" >&2; exit 2; }
is_pos_int "$POLL_INTERVAL" || { echo "fps-proof: --poll-interval must be a positive integer: $POLL_INTERVAL" >&2; exit 2; }
if [ -z "$TIMEOUT_SECONDS" ]; then
    TIMEOUT_SECONDS=$((REQUIRED_SECONDS + 900))
fi
is_pos_int "$TIMEOUT_SECONDS" || { echo "fps-proof: --timeout must be a positive integer: $TIMEOUT_SECONDS" >&2; exit 2; }

# --- Dispatch -----------------------------------------------------------------
REPORT_TMP=

report_and_exit() {
    # $1 source label, stdin already positioned on the log stream.
    REPORT_TMP=$(mktemp "${TMPDIR:-/tmp}/fps-proof.XXXXXX") || exit 2
    analyze_stream "$1" >"$REPORT_TMP"
    report_rc=$?
    cat "$REPORT_TMP"
    rm -f "$REPORT_TMP"
    if [ "$report_rc" = 0 ]; then
        echo 'fps-proof: PASS'
    else
        echo 'fps-proof: FAIL'
    fi
    exit "$report_rc"
}

case "$MODE" in
    selftest)
        run_self_test
        exit $? ;;
    stdin)
        report_and_exit 'stdin' ;;
    analyze)
        [ -n "$ANALYZE_FILE" ] || { echo 'fps-proof: --analyze needs a file' >&2; exit 2; }
        ANALYZE_FILE=$(resolve_path "$ANALYZE_FILE")
        if [ ! -f "$ANALYZE_FILE" ]; then
            echo "fps-proof: log file not found: $ANALYZE_FILE" >&2
            exit 2
        fi
        # report_and_exit reads stdin; feed it the file.
        exec <"$ANALYZE_FILE"
        report_and_exit "$ANALYZE_FILE" ;;
esac

# Live / tail modes.
if [ -z "$LAUNCHER" ]; then
    LAUNCHER=$ROOT/artifacts/phoenix-v81-launch-watch.sh
else
    LAUNCHER=$(resolve_path "$LAUNCHER")
fi
if [ -z "$LOGFILE" ]; then
    LOGFILE=$ROOT/artifacts/phoenix-v81/current-watch.log
else
    LOGFILE=$(resolve_path "$LOGFILE")
fi

trap on_signal INT TERM

REFRESHED=1
if [ "$MODE" = live ]; then
    REFRESHED=0
    if [ ! -f "$LAUNCHER" ]; then
        echo "fps-proof: launcher not found: $LAUNCHER" >&2
        echo 'fps-proof: pass a launcher as the first argument, or use --analyze/--stdin/--tail-existing' >&2
        exit 2
    fi
    command -v zsh >/dev/null 2>&1 || { echo 'fps-proof: zsh not found' >&2; exit 2; }
    if [ "$ALLOW_CONCURRENT" != 1 ]; then
        live=$(live_pids)
        if [ -n "$live" ]; then
            echo 'fps-proof: a xenora run already appears live (launcher/xenora PIDs):' >&2
            printf '%s\n' "$live" >&2
            echo 'fps-proof: refusing to launch over it. Use --tail-existing --log <log>, --analyze <log>, or --allow-concurrent.' >&2
            exit 2
        fi
    fi
    mkdir -p "$ROOT/artifacts/fps-proof" || exit 2
    stamp=$(date +%Y%m%d-%H%M%S)
    LAUNCHER_LOG=$ROOT/artifacts/fps-proof/$stamp.launcher.log
    START_EPOCH=$(date +%s)
    printf 'fps-proof: launching detached: zsh %s\n' "$LAUNCHER" >&2
    printf 'fps-proof: launcher output: %s\n' "$LAUNCHER_LOG" >&2
    printf 'fps-proof: tailing log: %s\n' "$LOGFILE" >&2
    case "$LAUNCHER" in
        *.sh|*.zsh) nohup zsh "$LAUNCHER" >"$LAUNCHER_LOG" 2>&1 & ;;
        *)
            if [ -x "$LAUNCHER" ]; then
                nohup "$LAUNCHER" >"$LAUNCHER_LOG" 2>&1 &
            else
                nohup zsh "$LAUNCHER" >"$LAUNCHER_LOG" 2>&1 &
            fi ;;
    esac
    LAUNCHER_PID=$!
    printf 'fps-proof: launcher pid=%s (killed at the end unless --keep)\n' "$LAUNCHER_PID" >&2
else
    START_EPOCH=$(date +%s)
    printf 'fps-proof: tailing existing log (no launch): %s\n' "$LOGFILE" >&2
fi

STOP_REASON=
last_total=-1
while :; do
    now=$(date +%s)
    elapsed=$((now - START_EPOCH))
    total=0
    if [ -f "$LOGFILE" ]; then
        if [ "$MODE" = live ] && [ "$REFRESHED" != 1 ]; then
            mtime=$(file_mtime "$LOGFILE")
            is_nonneg_int "$mtime" || mtime=0
            if [ "$mtime" -ge "$START_EPOCH" ]; then REFRESHED=1; fi
        fi
        if [ "$REFRESHED" = 1 ]; then
            total=$(count_nonfinal_buckets "$LOGFILE")
            is_nonneg_int "$total" || total=0
        fi
    fi
    eligible=$((total - EXCLUDE_FIRST))
    [ "$eligible" -lt 0 ] && eligible=0
    if [ "$total" != "$last_total" ]; then
        printf 'fps-proof: elapsed=%ss nonfinal_buckets=%s eligible=%s/%s\n' \
            "$elapsed" "$total" "$eligible" "$REQUIRED_SECONDS" >&2
        last_total=$total
    fi
    if [ "$eligible" -ge "$REQUIRED_SECONDS" ]; then
        STOP_REASON="reached $REQUIRED_SECONDS eligible buckets"
        break
    fi
    if [ "$MODE" = live ] && ! kill -0 "$LAUNCHER_PID" 2>/dev/null; then
        sleep 1
        if [ -f "$LOGFILE" ] && [ "$REFRESHED" = 1 ]; then
            total=$(count_nonfinal_buckets "$LOGFILE")
            is_nonneg_int "$total" || total=0
        fi
        STOP_REASON='launcher exited before the window completed'
        break
    fi
    if [ "$elapsed" -ge "$TIMEOUT_SECONDS" ]; then
        STOP_REASON="timeout after ${elapsed}s"
        break
    fi
    sleep "$POLL_INTERVAL"
done
printf 'fps-proof: stopping collection: %s\n' "$STOP_REASON" >&2

if [ "$MODE" = live ]; then
    if [ "$KEEP" = 1 ]; then
        printf 'fps-proof: --keep: launcher pid=%s left running; report below is a snapshot.\n' "$LAUNCHER_PID" >&2
    else
        kill_tree "$LAUNCHER_PID"
        LAUNCHER_PID=
        sleep 1
    fi
    if [ "$REFRESHED" != 1 ]; then
        echo 'fps-proof: the log was never refreshed by the launcher (stale log not judged)' >&2
        if [ -f "$LAUNCHER_LOG" ]; then
            echo 'fps-proof: last launcher output:' >&2
            tail -n 20 "$LAUNCHER_LOG" >&2
        fi
        exit 2
    fi
fi

if [ ! -f "$LOGFILE" ]; then
    echo "fps-proof: log file not found at end of run: $LOGFILE" >&2
    exit 2
fi

exec <"$LOGFILE"
report_and_exit "$LOGFILE"
