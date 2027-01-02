#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Run scripts/perf-lab.py with its usual arguments, or audit with --audit DIR.

Example (idle native macOS host, two prebuilt release dbt_bench binaries):
python3 benchmarks/cpu_ab/compare.py --baseline /path/to/a --baseline-checkout /src/a \
  --candidate /path/to/b --candidate-checkout /src/b --rounds 6 \
  --workload frame-loop --workload branch-loop --output artifacts/cpu-pairs

Only compare trusted builds. The benchmark checks guest outcomes and its Rust
comparator checks each pair. Offline auditing checks saved evidence consistency;
it cannot authenticate binaries or repeat those execution checks.
"""

import json
from pathlib import Path
import runpy
import statistics
import subprocess
import sys

LAB = runpy.run_path(str(Path(__file__).resolve().parents[2] / "scripts/perf-lab.py"))
SIDES = ("baseline", "candidate")


def require(condition, message):
    if not condition:
        raise ValueError(message)


def positive(value):
    return type(value) is int and value > 0


def validate(report, name, settings, variant):
    require(report["format_version"] == 1 and report["benchmark"] == "dbt_bench",
            "unexpected benchmark")
    host = report["host"]
    require(host["arch"] == "aarch64" and host["cpu"] and host["os"], "unknown host")
    require(report["build"]["debug_assertions"] is False
            and report["build"]["label"] == settings["BUILD_LABEL"], "build mismatch")
    require(report["source"]["revision"] == variant["revision"]
            and report["source"]["dirty"] is variant["tracked_changes"], "source mismatch")
    work = report["workload"]
    require(work["name"] == name and work["warmup_rounds"] == settings["WARMUP"],
            "workload or warmup mismatch")
    count = work["guest_instructions"]
    require(positive(count) and count <= work["instruction_budget"]
            and positive(work["guest_code_bytes"])
            and report["cold_dbt_metrics"]["instructions_executed"] == count,
            "invalid workload or retirement count")
    details = report["dispatch_details"]
    mode = settings["LINKING"]
    require(mode in ("off", "on", "native")
            and details["block_linking"] is (mode != "off")
            and details["native_branch_publication"] is (mode == "native")
            and details["paired_sampling"] is False
            and (details["profile"] is not None) == bool(settings["PROFILE"]),
            "dispatch settings mismatch")
    for phase in LAB["SERIES"]:
        timing = report["timings"][phase]
        values = [timing[key] for key in ("min_ns", "median_ns", "p95_ns", "p99_ns", "max_ns")]
        require(timing["samples"] == settings["SAMPLES"] and all(map(positive, values))
                and values == sorted(values), f"invalid {phase} samples or distribution")
    dimensions = None
    if name == "frame-loop":
        frame = report["frame_loop"]
        dimensions = (frame["frames"], frame["updates_per_frame"])
        require(all(map(positive, dimensions)), "invalid frame dimensions")
    return host, work, dimensions


def audit(root):
    def read(filename):
        return json.loads((root / filename).read_text(encoding="utf-8"))

    meta = read("metadata.json")
    saved = read("paired-ratios.json")
    names = list(saved)
    require(meta["format_version"] == 1 and names and set(names) <= set(LAB["WORKLOADS"]),
            "invalid lab metadata or workloads")
    settings = meta["settings"]
    require(positive(settings["SAMPLES"]) and 3 <= settings["SAMPLES"] <= 1001
            and type(settings["WARMUP"]) is int and 0 <= settings["WARMUP"] <= 100
            and settings["PROFILE"] in (0, 1), "invalid sampling settings")
    rounds = len(meta["order"]) // len(names)
    expected = [[n, i, list(order)] for n, i, order in LAB["plan"](names, rounds)]
    require(1 <= rounds <= 10 and meta["order"] == expected, "incomplete or reordered pairs")
    output = {}
    common_host = None
    for name in names:
        pairs = []
        reference = None
        for index in range(1, rounds + 1):
            stem = f"{name}-{index:02}"
            log = (root / f"{stem}-comparison.log").read_text(encoding="utf-8")
            require(all(marker in log for marker in (
                "Baseline:", "Candidate:", "Sampling: single-mode -> single-mode",
                "Interpreter:", "Cold DBT:", "Warm DBT:",
            )), f"{stem}: incomplete comparison")
            pair = {}
            for side in SIDES:
                filename = f"{stem}-{side}.json"
                report = read(filename)
                try:
                    identity = validate(report, name, meta["settings"], meta["variants"][side])
                except (KeyError, ValueError, TypeError) as error:
                    raise ValueError(f"{filename}: {error}") from error
                common_host = common_host or identity[0]
                reference = reference or identity
                require(identity == reference and identity[0] == common_host,
                        f"{filename}: host, workload or frame dimensions changed")
                pair[side] = report["timings"]
            pairs.append(pair)
        output[name] = {}
        for phase in LAB["SERIES"]:
            summary = {}
            for metric in ("median_ns", "p95_ns", "p99_ns"):
                a, b = [[pair[side][phase][metric] for pair in pairs] for side in SIDES]
                ratios = [y / x for x, y in zip(a, b)]
                ratio = statistics.median(ratios)
                if metric == "median_ns":
                    require(saved[name][phase] == {"candidate_over_baseline": ratios, "median": ratio},
                            f"{name}/{phase}: paired ratios disagree")
                summary[metric] = {
                    "baseline_round_median": statistics.median(a),
                    "candidate_round_median": statistics.median(b),
                    "paired_change_percent": 100 * (ratio - 1),
                    "candidate_over_baseline": ratios,
                }
            output[name][phase] = summary
    return output


def main():
    if sys.argv[1:2] == ["--audit"]:
        require(len(sys.argv) == 3, "usage: compare.py --audit DIR")
        root = Path(sys.argv[2])
    else:
        args = LAB["arguments"]()
        LAB["evaluate"](args)
        if args.dry_run:
            return
        root = args.output
    summary = audit(root)
    if sys.argv[1:2] == ["--audit"]:
        print(json.dumps(summary, indent=2, allow_nan=False))
    else:
        LAB["write_json"](root / "cpu-summary.json", summary)
        print(f"Checked CPU sample timings: {root / 'cpu-summary.json'}")


if __name__ == "__main__":
    try:
        main()
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        sys.exit(f"cpu-ab: {error}")
