#!/usr/bin/env python3
"""Sentinel benchmark runner: repeated command timing with environment facts.

Runs an existing command (for example a targeted cargo test or the
xenora-bench binary) N times, records wall-clock samples plus revision,
toolchain, OS and architecture context, and writes versioned JSON with
median/min/max. It invents no workloads of its own; use the repository's
benchmark harness (scripts/benchmark.sh) for workload execution.
"""
import argparse
import json
import statistics
import subprocess
import sys
import time
from pathlib import Path


def environment(repo):
    def run(args):
        try:
            out = subprocess.run(args, cwd=repo, capture_output=True, text=True, timeout=30)
            return out.stdout.strip().splitlines()[0] if out.returncode == 0 and out.stdout.strip() else None
        except (OSError, subprocess.TimeoutExpired):
            return None

    return {
        "revision": run(["git", "rev-parse", "HEAD"]),
        "rustc": run(["rustc", "--version"]),
        "arch": run(["uname", "-m"]),
        "os": run(["sw_vers", "-productVersion"]),
    }


def measure(command, repeats, timeout):
    samples = []
    failures = 0
    for _ in range(repeats):
        start = time.perf_counter()
        try:
            ran = subprocess.run(command, shell=True, capture_output=True, text=True, timeout=timeout)
            failures += 0 if ran.returncode == 0 else 1
        except subprocess.TimeoutExpired:
            failures += 1
        samples.append(time.perf_counter() - start)
    return {
        "samples_seconds": samples,
        "median_seconds": statistics.median(samples) if samples else None,
        "min_seconds": min(samples) if samples else None,
        "max_seconds": max(samples) if samples else None,
        "failures": failures,
    }


def main(argv=None):
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--command", required=True)
    parser.add_argument("--repeats", type=int, default=3)
    parser.add_argument("--timeout", type=int, default=1800)
    parser.add_argument("--repo", type=Path, default=Path("."))
    parser.add_argument("--output", type=Path, required=True)
    args = parser.parse_args(argv)
    report = {
        "schema_version": 1,
        "command": args.command,
        "repeats": args.repeats,
        "environment": environment(args.repo),
        "result": measure(args.command, args.repeats, args.timeout),
    }
    args.output.write_text(json.dumps(report, indent=1, sort_keys=True) + "\n", encoding="utf-8")
    print(f"median {report['result']['median_seconds']:.3f}s over {args.repeats} runs")
    return 0 if report["result"]["failures"] == 0 else 1


if __name__ == "__main__":
    raise SystemExit(main())
