#!/usr/bin/env python3
"""Summarize repeated dbt_bench profile passes with bootstrap confidence intervals.

Reads the files written by run.sh and prints a Markdown report. Every interval
is a percentile bootstrap over the per-process samples (the profile pass is a
single instrumented execution per process, so a process is one sample).
"""
import argparse
import glob
import json
import math
import random
import statistics
from pathlib import Path

FIELDS = [
    "block_selection_ns",
    "translation_ns",
    "decode_ns",
    "codegen_ns",
    "jit_publish_ns",
    "native_dispatch_ns",
    "verified_cache_bytes",
    "guest_memory_helper_calls",
]


def bootstrap_ci(values, statistic=statistics.median, resamples=10_000, seed=1):
    if len(values) < 2:
        return (float("nan"), float("nan"))
    rng = random.Random(seed)
    n = len(values)
    stats = []
    for _ in range(resamples):
        stats.append(statistic([values[rng.randrange(n)] for _ in range(n)]))
    stats.sort()
    lo = stats[int(0.025 * resamples)]
    hi = stats[int(0.975 * resamples) - 1]
    return (lo, hi)


def describe(values):
    med = statistics.median(values)
    mean = statistics.fmean(values)
    sd = statistics.stdev(values) if len(values) > 1 else float("nan")
    lo, hi = bootstrap_ci(values)
    cv = sd / mean if mean else float("nan")
    return dict(n=len(values), median=med, mean=mean, sd=sd, cv=cv, lo=lo, hi=hi)


def mde(sd, n, power_z=0.84, alpha_z=1.96):
    """Two-sided 95% minimum detectable effect on the mean at ~80% power."""
    if not n or math.isnan(sd):
        return float("nan")
    return (alpha_z + power_z) * sd / math.sqrt(n)


def load(out):
    documents = {}
    for path in sorted(glob.glob(str(Path(out) / "profile-*-samples-*.json"))):
        name = Path(path).stem
        # profile-<p>-samples-<s>-<round>
        _, profile, _, samples, round_no = name.split("-")
        try:
            documents[(int(profile), int(samples), int(round_no))] = json.loads(
                Path(path).read_text()
            )
        except json.JSONDecodeError:
            continue
    return documents


def wall_seconds(out):
    result = {}
    for path in glob.glob(str(Path(out) / "profile-*-samples-*.time")):
        name = Path(path).stem
        _, profile, _, samples, round_no = name.split("-")
        text = Path(path).read_text()
        real = None
        for line in text.splitlines():
            if line.startswith("real "):
                real = float(line.split()[1])
        if real is not None:
            result.setdefault((int(profile), int(samples)), []).append(real)
    return result


COUNT_FIELDS = {"verified_cache_bytes", "guest_memory_helper_calls"}


def fmt_ns(v):
    return f"{v / 1000:.1f} µs"


def fmt_field(field, v):
    return f"{v:.0f}" if field in COUNT_FIELDS else fmt_ns(v)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument(
        "--out",
        default="artifacts/measurement-quality/dbt-profile",
        help="directory written by run.sh",
    )
    args = parser.parse_args()

    documents = load(args.out)
    if not documents:
        raise SystemExit(f"no profile JSON in {args.out}")

    print("# dbt_bench profile split\n")

    # Phase split per workload phase (cold/warm) from the profile-enabled runs.
    for phase in ("cold", "warm"):
        print(f"## {phase} pass\n")
        print("| field | n | median | mean | sd | CV | 95% CI | MDE (mean) |")
        print("| --- | ---: | ---: | ---: | ---: | ---: | --- | ---: |")
        rows = {}
        for field in FIELDS:
            values = [
                doc["dispatch_details"]["profile"][phase][field]
                for (profile, samples, _), doc in documents.items()
                if profile == 1 and samples == 1
            ]
            if not values:
                continue
            d = describe(values)
            rows[field] = d
            print(
                f"| {field} | {d['n']} | {fmt_field(field, d['median'])} | "
                f"{fmt_field(field, d['mean'])} | {fmt_field(field, d['sd'])} | "
                f"{d['cv']:.2f} | "
                f"[{fmt_field(field, d['lo'])}, {fmt_field(field, d['hi'])}] | "
                f"{fmt_field(field, mde(d['sd'], d['n']))} |"
            )
        if "block_selection_ns" in rows and "native_dispatch_ns" in rows:
            sel = rows["block_selection_ns"]["median"]
            disp = rows["native_dispatch_ns"]["median"]
            print(
                f"\nMedian selection {fmt_ns(sel)} vs dispatch {fmt_ns(disp)} "
                f"({sel / disp:.2f}x). Documented baseline: 444 µs vs 314 µs (1.41x).\n"
            )

    # Timed medians with the profile pass on and off (full-sample runs).
    print("## Timed medians, profile on vs off (101 samples)\n")
    print("| phase | profile | n | median | 95% CI |")
    print("| --- | ---: | ---: | ---: | --- |")
    for phase in ("cold_dbt", "warm_dbt", "interpreter"):
        for profile in (0, 1):
            values = [
                doc["timings"][phase]["median_ns"]
                for (p, samples, _), doc in documents.items()
                if p == profile and samples == 101
            ]
            if not values:
                continue
            d = describe(values)
            print(
                f"| {phase} | {profile} | {d['n']} | {d['median']:.0f} ns | "
                f"[{d['lo']:.0f}, {d['hi']:.0f}] ns |"
            )
    print()

    # Process wall time is the direct instrumentation-overhead observable in
    # the fast rounds: profile=1 runs the extra instrumented pass.
    walls = wall_seconds(args.out)
    print("## Process wall time (instrumentation overhead)\n")
    print("| samples | profile | n | median s | 95% CI |")
    print("| ---: | ---: | ---: | ---: | --- |")
    for samples in (1, 101):
        for profile in (0, 1):
            values = walls.get((profile, samples))
            if not values:
                continue
            d = describe(values)
            print(
                f"| {samples} | {profile} | {d['n']} | {d['median']:.3f} | "
                f"[{d['lo']:.3f}, {d['hi']:.3f}] |"
            )
        a = walls.get((0, samples))
        b = walls.get((1, samples))
        if a and b:
            print(
                f"\nMedian wall-time cost of enabling the profile pass at "
                f"{samples} sample(s): {statistics.median(b) - statistics.median(a):+.3f} s\n"
            )


if __name__ == "__main__":
    main()
