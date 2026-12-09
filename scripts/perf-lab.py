#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Interleave correctness-checked DBT benchmarks from two native release builds."""

import argparse
import hashlib
import json
import os
from pathlib import Path
import platform
import statistics
import subprocess
import sys
import time

WORKLOADS = (
    "add-chain", "branch-loop", "call-return-loop", "checked-memory",
    "fp-loop", "crypto-loop", "indirect-call-loop", "frame-loop",
)
SERIES = ("interpreter", "cold_dbt", "warm_dbt")
PREFIX = "XENORA_DBT_BENCH_"


def command(*args, cwd=None):
    try:
        result = subprocess.run(
            args, cwd=cwd, capture_output=True, text=True, timeout=5, check=True
        )
    except (OSError, subprocess.SubprocessError):
        return None
    return result.stdout.strip()


def power():
    battery = command("/usr/bin/pmset", "-g", "batt")
    thermal = command("/usr/bin/pmset", "-g", "therm")
    return {
        "power_source": battery.splitlines()[0] if battery else None,
        "pmset_thermal": thermal,
        "load_average": os.getloadavg(),
        "system_swap": command("/usr/sbin/sysctl", "-n", "vm.swapusage"),
        "unix_time": time.time(),
    }


def executable_info(binary, checkout):
    file_type = command("/usr/bin/file", "-b", str(binary))
    slices = command("/usr/bin/lipo", "-archs", str(binary))
    libraries = command("/usr/bin/otool", "-arch", "arm64", "-L", str(binary))
    if not file_type or "Mach-O" not in file_type or "executable" not in file_type:
        raise ValueError(f"{binary.name} must be a Mach-O executable")
    if not slices or "arm64" not in slices.split() or not libraries:
        raise ValueError(f"{binary.name} needs a verifiable arm64 slice")
    revision = command("git", "rev-parse", "HEAD", cwd=checkout)
    status = command("git", "status", "--porcelain", "--untracked-files=no", cwd=checkout)
    if not revision or status is None:
        raise ValueError("could not read the benchmark checkout's revision and tracked status")
    digest = hashlib.sha256()
    with binary.open("rb") as stream:
        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
            digest.update(chunk)
    return {
        "sha256": digest.hexdigest(),
        "revision": revision,
        "tracked_changes": bool(status),
        "file_type": file_type,
        "architectures": slices.split(),
    }


def write_json(path, data):
    path.write_text(json.dumps(data, indent=2, allow_nan=False) + "\n", encoding="utf-8")


def invoke(binary, checkout, overrides, log, deadline, measure_memory=False):
    env = {key: value for key, value in os.environ.items() if not key.startswith(PREFIX)}
    env.update({PREFIX + key: str(value) for key, value in overrides.items()})
    timeout = min(90, deadline - time.monotonic())
    if timeout <= 0:
        raise ValueError("benchmark time budget exhausted")
    timing = ["/usr/bin/time", "-lp"] if measure_memory else []
    with log.open("w", encoding="utf-8") as stream:
        result = subprocess.run(
            ["/usr/bin/arch", "-arm64", *timing, str(binary)],
            cwd=checkout, env=env, stdout=stream, stderr=subprocess.STDOUT,
            timeout=timeout, check=False,
        )
    if result.returncode:
        raise ValueError(f"benchmark exited with status {result.returncode}. See {log.name}")


def memory_peaks(log):
    fields = {
        "maximum resident set size": "peak_resident_bytes",
        "peak memory footprint": "peak_physical_footprint_bytes",
    }
    peaks = dict.fromkeys(fields.values())
    for line in log.read_text(encoding="utf-8").splitlines():
        parts = line.split(maxsplit=1)
        if len(parts) == 2 and parts[1] in fields and parts[0].isascii() and parts[0].isdigit():
            peaks[fields[parts[1]]] = int(parts[0])
    return peaks


def run(variant, settings, binary, checkout, expected, raw, deadline):
    before = power()
    log = raw.with_suffix(".log")
    snapshots = raw.with_suffix(".environment.json")
    try:
        invoke(binary, checkout, {**settings, "JSON": raw}, log, deadline, measure_memory=True)
        with raw.open(encoding="utf-8") as stream:
            report = json.load(stream)
        if report["format_version"] != 1 or report["benchmark"] != "dbt_bench":
            raise ValueError(f"unexpected benchmark format in {raw.name}")
        if report["host"]["arch"] != "aarch64" or report["build"]["debug_assertions"]:
            raise ValueError(f"{variant} must use a native arm64 release benchmark")
        if report["source"] != {
            "revision": expected["revision"], "dirty": expected["tracked_changes"],
        }:
            raise ValueError(f"{variant} checkout changed during the benchmark")
        if report["workload"]["name"] != settings["WORKLOAD"]:
            raise ValueError(f"incorrect workload in {raw.name}")
        return report
    finally:
        write_json(snapshots, {
            "before": before,
            "after": power(),
            "benchmark_process": memory_peaks(log) if log.is_file() else None,
        })


def plan(workloads, rounds):
    for workload in workloads:
        for index in range(rounds):
            order = ("baseline", "candidate") if index % 2 == 0 else ("candidate", "baseline")
            yield workload, index + 1, order


def bounded_int(low, high):
    def parse(value):
        try:
            number = int(value)
        except ValueError:
            raise argparse.ArgumentTypeError("expected an integer") from None
        if not low <= number <= high:
            raise argparse.ArgumentTypeError(f"expected a value from {low} through {high}")
        return number
    return parse


def arguments():
    parser = argparse.ArgumentParser(description=__doc__)
    for variant in ("baseline", "candidate"):
        parser.add_argument(f"--{variant}", required=True, type=Path)
        parser.add_argument(f"--{variant}-checkout", required=True, type=Path)
    parser.add_argument("--output", required=True, type=Path, help="new directory for raw evidence")
    parser.add_argument("--workload", action="append", choices=WORKLOADS)
    parser.add_argument("--rounds", default=3, type=bounded_int(1, 10))
    parser.add_argument("--samples", default=101, type=bounded_int(3, 1001))
    parser.add_argument("--warmup", default=10, type=bounded_int(0, 100))
    parser.add_argument("--time-budget", default=900, type=bounded_int(30, 1800), metavar="SECONDS")
    parser.add_argument("--linking", default="on", choices=("off", "on", "native"))
    parser.add_argument("--build-label", default="cargo-bench", help="common release build settings")
    parser.add_argument("--profile", action="store_true", help="collect separate DBT profile samples")
    parser.add_argument("--dry-run", action="store_true", help="print the run order without launching")
    args = parser.parse_args()
    args.workload = list(dict.fromkeys(args.workload or ["frame-loop"]))
    return args


def evaluate(args):
    rounds = list(plan(args.workload, args.rounds))
    if args.dry_run:
        for workload, index, order in rounds:
            print(f"{workload} round {index}  {' then '.join(order)}")
        return
    if platform.system() != "Darwin" or platform.machine() != "arm64":
        raise ValueError("run the lab from a native arm64 Python process on macOS")
    variants = {
        name: (
            getattr(args, name).resolve(strict=True),
            getattr(args, f"{name}_checkout").resolve(strict=True),
        )
        for name in ("baseline", "candidate")
    }
    fingerprints = {name: executable_info(*paths) for name, paths in variants.items()}
    output = args.output.resolve()
    # The Rust comparator uses a comma to separate the two file paths.
    if "," in str(output):
        raise ValueError("choose an output path without commas")
    output.mkdir(parents=True, exist_ok=False)
    deadline = time.monotonic() + args.time_budget
    settings = {
        "SAMPLES": args.samples,
        "WARMUP": args.warmup,
        "LINKING": args.linking,
        "BUILD_LABEL": args.build_label,
        "PROFILE": int(args.profile),
    }
    write_json(output / "metadata.json", {
        "format_version": 1,
        "host": {
            "chip": command("/usr/sbin/sysctl", "-n", "machdep.cpu.brand_string"),
            "ram_bytes": command("/usr/sbin/sysctl", "-n", "hw.memsize"),
            "logical_cpus": os.cpu_count(),
            "os": platform.mac_ver()[0],
            "sdk": command("/usr/bin/xcrun", "--show-sdk-version"),
        },
        "variants": fingerprints,
        "settings": settings,
        "order": rounds,
        "time_budget_s": args.time_budget,
    })
    outcomes = {workload: {phase: [] for phase in SERIES} for workload in args.workload}
    for workload, index, order in rounds:
        paths, reports = {}, {}
        stem = f"{workload}-{index:02}"
        for name in order:
            paths[name] = output / f"{stem}-{name}.json"
            reports[name] = run(
                name, {**settings, "WORKLOAD": workload}, *variants[name],
                fingerprints[name], paths[name], deadline,
            )
        invoke(*variants["candidate"], {
            "COMPARE": f"{paths['baseline']},{paths['candidate']}"
        }, output / f"{stem}-comparison.log", deadline)
        for phase in SERIES:
            before = reports["baseline"]["timings"][phase]["median_ns"]
            after = reports["candidate"]["timings"][phase]["median_ns"]
            if before <= 0 or after <= 0:
                raise ValueError(f"nonpositive {phase} median in round {stem}")
            outcomes[workload][phase].append(after / before)
    write_json(output / "paired-ratios.json", {
        workload: {
            phase: {"candidate_over_baseline": ratios, "median": statistics.median(ratios)}
            for phase, ratios in phases.items()
        }
        for workload, phases in outcomes.items()
    })
    print(f"Completed {len(rounds)} checked pairs. Raw reports are in {output}.")


if __name__ == "__main__":
    try:
        evaluate(arguments())
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        sys.exit(f"perf-lab: {error}")
