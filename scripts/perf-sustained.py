#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run the authored CPU frame loop for two minutes and sample host thermal state."""

import argparse
from hashlib import sha256
import json
from math import isfinite
import os
from pathlib import Path
import platform
import statistics
import subprocess
import sys
import time


DURATION_SECONDS = 120
CHUNK_TIMEOUT_SECONDS = 30
SAMPLES_PER_PHASE = 1001
BUILD_LABEL = "release-fat-lto"
PHASES = ("interpreter", "cold_dbt", "warm_dbt")
WARM_PERCENTILES = ("median_ns", "p95_ns", "p99_ns")


def query(*args, cwd=None):
    try:
        result = subprocess.run(args, cwd=cwd, capture_output=True, text=True, timeout=5, check=True)
    except (OSError, subprocess.SubprocessError):
        return None
    return result.stdout.strip()


def native_hash(path):
    description = query("/usr/bin/file", "-b", path)
    slices = query("/usr/bin/lipo", "-archs", path)
    dependencies = query("/usr/bin/otool", "-arch", "arm64", "-L", path)
    if (
        not description or "Mach-O" not in description or "executable" not in description
        or not slices or "arm64" not in slices.split() or not dependencies
    ):
        raise ValueError(f"{path.name} requires a verifiable arm64 Mach-O executable")
    return sha256(path.read_bytes()).hexdigest()


def host_state():
    source = query("/usr/bin/pmset", "-g", "batt")
    return {
        "load_average": os.getloadavg(),
        "power_source": source.splitlines()[0] if source else None,
        "system_swap": query("/usr/sbin/sysctl", "-n", "vm.swapusage"),
    }


def run_chunk(binary, checkout, env, prefix):
    report = prefix.with_suffix(".json")
    with prefix.with_suffix(".log").open("wb") as log:
        subprocess.run(
            ["/usr/bin/arch", "-arm64", binary], cwd=checkout,
            env=dict(env, XENORA_DBT_BENCH_JSON=str(report)), stdout=log,
            stderr=subprocess.STDOUT, check=True, timeout=CHUNK_TIMEOUT_SECONDS,
        )
    return json.loads(report.read_text(encoding="utf-8"))


def measure(binary, checkout, sampler, output, revision):
    env = {key: value for key, value in os.environ.items() if not key.startswith("XENORA_DBT_BENCH_")}
    env.update(
        XENORA_DBT_BENCH_WORKLOAD="frame-loop", XENORA_DBT_BENCH_LINKING="on",
        XENORA_DBT_BENCH_PROFILE="0", XENORA_DBT_BENCH_WARMUP="10",
        XENORA_DBT_BENCH_SAMPLES=str(SAMPLES_PER_PHASE), XENORA_DBT_BENCH_BUILD_LABEL=BUILD_LABEL,
    )
    records = []
    workload = None
    with (output / "thermal.jsonl").open("wb") as telemetry:
        wall_start = time.time()
        observer = subprocess.Popen(["/usr/bin/arch", "-arm64", sampler, "33"], stdout=telemetry)
        started = time.monotonic()
        try:
            while time.monotonic() - started < DURATION_SECONDS:
                index = len(records) + 1
                begin = time.monotonic() - started
                unix_start = time.time()
                result = run_chunk(binary, checkout, env, output / f"chunk-{index:03d}")
                if workload is None:
                    workload = result["workload"]
                warm = {key: result["timings"]["warm_dbt"][key] for key in WARM_PERCENTILES}
                p50, p95, p99 = warm.values()
                details = result["dispatch_details"]
                if (
                    result["format_version"] != 1 or result["benchmark"] != "dbt_bench"
                    or result["workload"] != workload or workload["name"] != "frame-loop"
                    or result["source"] != {"revision": revision, "dirty": False}
                    or result["host"]["arch"] != "aarch64"
                    or result["build"] != {"label": BUILD_LABEL, "debug_assertions": False}
                    or result["cold_dbt_metrics"]["native_bytes_emitted"] <= 0
                    or result["cold_dbt_metrics"]["instructions_executed"] != workload["guest_instructions"]
                    or not details["block_linking"] or details["native_branch_publication"] or details["paired_sampling"]
                    or not (0 < p50 <= p95 <= p99 and isfinite(p99))
                    or any(result["timings"][phase]["samples"] != SAMPLES_PER_PHASE for phase in PHASES)
                ):
                    raise ValueError(f"unexpected benchmark evidence for chunk {index}")
                records.append({
                    "start_s": begin, "end_s": time.monotonic() - started,
                    "unix_start_s": unix_start, "unix_end_s": time.time(),
                    "warm_dbt_ns": warm,
                })
        finally:
            initial_observer_status = observer.poll()
            if initial_observer_status is None:
                observer.terminate()
                try:
                    observer.wait(timeout=10)
                except subprocess.TimeoutExpired:
                    observer.kill()
                    observer.wait(timeout=10)
    if initial_observer_status not in (0, None):
        raise ValueError(f"thermal sampler exited with status {initial_observer_status}")
    with (output / "thermal-final.json").open("wb") as telemetry:
        subprocess.run(["/usr/bin/arch", "-arm64", sampler, "1"], stdout=telemetry, check=True, timeout=10)

    samples = [json.loads(row) for row in (output / "thermal.jsonl").read_text(encoding="utf-8").splitlines()]
    final_reading = json.loads((output / "thermal-final.json").read_text(encoding="utf-8"))
    times = [sample["unix_time_s"] for sample in samples]
    uptimes = [sample["monotonic_uptime_s"] for sample in samples]
    wall_end = records[-1]["unix_end_s"]
    if (
        len(times) < 20 or not wall_start <= times[0] <= wall_start + 6
        or times[-1] < wall_end - 7 or not wall_end <= final_reading["unix_time_s"] <= wall_end + 10
        or any(not 0 < second - first <= 7 for first, second in zip(uptimes, uptimes[1:]))
    ):
        raise ValueError("incomplete thermal sampling window")
    states = sorted({sample["thermal_state"] for sample in [*samples, final_reading]})
    if not set(states) <= {"nominal", "fair", "serious", "critical"}:
        raise ValueError("unrecognized thermal state")
    return records, workload, states, len(samples) + 1


def period(records):
    return {
        "chunks": len(records),
        "warm_dbt_ns": {
            key: statistics.median(chunk["warm_dbt_ns"][key] for chunk in records) if records else None
            for key in WARM_PERCENTILES
        },
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, required=True, help="native release dbt_bench executable")
    parser.add_argument("--checkout", type=Path, default=Path.cwd(), help="clean checkout used for the build")
    parser.add_argument("--thermal-sampler", type=Path, required=True, help="compiled perf-host-thermal.m")
    parser.add_argument("--output", type=Path, required=True, help="new directory under local artifacts")
    args = parser.parse_args()
    try:
        if sys.platform != "darwin" or platform.machine() != "arm64":
            raise ValueError("native arm64 macOS required")
        binary = args.binary.resolve(strict=True)
        checkout = args.checkout.resolve(strict=True)
        sampler = args.thermal_sampler.resolve(strict=True)
        output = args.output.resolve()
        revision = query("git", "rev-parse", "HEAD", cwd=checkout)
        if not revision or query("git", "status", "--porcelain", "--untracked-files=no", cwd=checkout) != "":
            raise ValueError("sustained benchmark source must be clean")
        binary_digest = native_hash(binary)
        sampler_digest = native_hash(sampler)
        output.mkdir(parents=True, exist_ok=False)
        before = host_state()
        records, workload, states, sample_count = measure(binary, checkout, sampler, output, revision)
        after = host_state()
        elapsed = records[-1]["end_s"]
        if elapsed < DURATION_SECONDS:
            raise ValueError("benchmark chunks did not reach the full wall-time window")
        report = {
            "revision": revision, "binary_sha256": binary_digest, "thermal_sampler_sha256": sampler_digest,
            "declared_build": BUILD_LABEL, "workload": workload, "elapsed_s": elapsed,
            "checked_chunks": len(records), "thermal_samples": sample_count, "thermal_states": states,
            "host": {
                "chip": query("/usr/sbin/sysctl", "-n", "machdep.cpu.brand_string"),
                "macos_version": query("/usr/bin/sw_vers", "-productVersion"),
                "active_sdk_version": query("/usr/bin/xcrun", "--sdk", "macosx", "--show-sdk-version"),
            },
            "before": before, "after": after,
            "early": period([chunk for chunk in records if chunk["end_s"] <= 30]),
            "late": period([chunk for chunk in records if chunk["start_s"] >= elapsed - 30]),
            "chunks": records,
        }
        (output / "summary.json").write_text(json.dumps(report, indent=2, allow_nan=False) + "\n", encoding="utf-8")
        print(f"Verified {len(records)} chunks across {elapsed:.2f} wall seconds. Thermal states: {', '.join(states)}.")
        print(args.output / "summary.json")
    except (KeyError, OSError, TypeError, ValueError, subprocess.SubprocessError) as error:
        parser.exit(1, f"{error}\n")


if __name__ == "__main__":
    main()
