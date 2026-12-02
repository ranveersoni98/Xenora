#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Operation OVERDRIVE performance CLI (`tools/performance/overdrive.py`).

Provides reproducible Apple Silicon performance collection, regression detection,
before/after comparisons, dependency footprint auditing, and JSON/Markdown reporting
in an isolated directory without modifying active runtime implementations.
"""

from __future__ import annotations

import argparse
from datetime import datetime, timezone
import json
from pathlib import Path
import sys
import tempfile

from xenora_perf.dep_audit import audit_dependencies
from xenora_perf.metrics import (
    SCHEMA_VERSION,
    HostEnvironment,
    MetricRecord,
    collect_cli_suite,
    collect_dbt_bench,
    collect_guest_ips,
    collect_v8_suite,
    collect_xenora_bench,
)
from xenora_perf.regress import IncompatibleReports, compare_reports
from xenora_perf.report import (
    render_comparison_markdown,
    render_dep_audit_markdown,
    render_report_markdown,
    write_json,
)

REPO_ROOT = Path(__file__).resolve().parents[2]


def _default_bin(name: str) -> Path:
    return REPO_ROOT / "target" / "release" / name


def cmd_collect(args: argparse.Namespace) -> int:
    env = HostEnvironment.detect(REPO_ROOT)
    cli_bin = args.cli or _default_bin("xenora")
    bench_bin = args.bench or _default_bin("xenora-bench")
    v8_bin = args.v8 or _default_bin("xenora-acceptance")

    suites = set(args.suite or ["cli", "ips", "dbt"])
    if "all" in suites:
        suites = {"cli", "ips", "dbt", "v8", "metal"}

    records: list[MetricRecord] = []
    with tempfile.TemporaryDirectory(prefix="xenora-overdrive-") as tmp:
        scratch = Path(tmp)
        if "cli" in suites:
            if not cli_bin.is_file():
                raise FileNotFoundError(f"missing CLI binary: {cli_bin}")
            records.extend(collect_cli_suite(REPO_ROOT, cli_bin, scratch / "cli", reps=args.reps))
        if "ips" in suites:
            if not cli_bin.is_file():
                raise FileNotFoundError(f"missing CLI binary: {cli_bin}")
            records.extend(
                collect_guest_ips(
                    REPO_ROOT,
                    cli_bin,
                    scratch / "ips",
                    iterations=args.ips_iterations,
                    reps=min(args.reps, 7),
                )
            )
        if "dbt" in suites:
            records.extend(collect_dbt_bench(REPO_ROOT, scratch / "dbt"))
        if "v8" in suites:
            if not v8_bin.is_file():
                raise FileNotFoundError(f"missing acceptance binary: {v8_bin}")
            records.extend(collect_v8_suite(REPO_ROOT, v8_bin, scratch / "v8", quick=args.quick))
        if "metal" in suites:
            if not bench_bin.is_file():
                raise FileNotFoundError(f"missing benchmark binary: {bench_bin}")
            records.extend(collect_xenora_bench(REPO_ROOT, bench_bin, scratch / "metal"))

    payload = {
        "schema_version": SCHEMA_VERSION,
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "environment": env.to_dict(),
        "metrics": [r.to_dict() for r in records],
    }

    if args.json_out:
        write_json(args.json_out, payload)
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(render_report_markdown(payload), encoding="utf-8")
    if not args.json_out and not args.md_out:
        sys.stdout.write(render_report_markdown(payload))
    return 0


def cmd_compare(args: argparse.Namespace) -> int:
    baseline = json.loads(args.baseline.read_text(encoding="utf-8"))
    candidate = json.loads(args.candidate.read_text(encoding="utf-8"))
    comparison = compare_reports(
        baseline,
        candidate,
        threshold=args.threshold,
        noise_floor=args.noise_floor,
        allow_host_mismatch=args.allow_host_mismatch,
    )
    if args.json_out:
        write_json(args.json_out, comparison)
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(render_comparison_markdown(comparison), encoding="utf-8")
    if not args.json_out and not args.md_out:
        sys.stdout.write(render_comparison_markdown(comparison))
    return 1 if comparison["summary"]["has_regressions"] else 0


def cmd_deps(args: argparse.Namespace) -> int:
    audit = audit_dependencies(REPO_ROOT)
    if args.json_out:
        write_json(args.json_out, audit)
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(render_dep_audit_markdown(audit), encoding="utf-8")
    if not args.json_out and not args.md_out:
        sys.stdout.write(render_dep_audit_markdown(audit))
    return 0


def cmd_summary(args: argparse.Namespace) -> int:
    report = json.loads(args.report.read_text(encoding="utf-8"))
    sys.stdout.write(render_report_markdown(report))
    return 0


def build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_collect = sub.add_parser("collect", help="collect reproducible Xenora benchmarks")
    p_collect.add_argument(
        "--suite",
        action="append",
        choices=["cli", "ips", "dbt", "v8", "metal", "all"],
        help="suite to run (repeatable; default: cli, ips, dbt)",
    )
    p_collect.add_argument("--cli", type=Path, help="path to xenora release binary")
    p_collect.add_argument("--bench", type=Path, help="path to xenora-bench release binary")
    p_collect.add_argument("--v8", type=Path, help="path to xenora-acceptance release binary")
    p_collect.add_argument("--reps", type=int, default=7, help="measured repetitions for CLI suites")
    p_collect.add_argument("--ips-iterations", type=int, default=25_000_000, help="loop count for guest IPS")
    p_collect.add_argument("--quick", action="store_true", help="pass --quick to V8 when debugging")
    p_collect.add_argument("--json-out", type=Path, help="write machine-readable JSON report")
    p_collect.add_argument("--md-out", type=Path, help="write Markdown summary report")

    p_compare = sub.add_parser("compare", help="detect regressions between two JSON reports")
    p_compare.add_argument("baseline", type=Path)
    p_compare.add_argument("candidate", type=Path)
    p_compare.add_argument("--threshold", type=float, default=1.10)
    p_compare.add_argument("--noise-floor", type=float, default=0.03)
    p_compare.add_argument("--allow-host-mismatch", action="store_true")
    p_compare.add_argument("--json-out", type=Path)
    p_compare.add_argument("--md-out", type=Path)

    p_deps = sub.add_parser("deps", help="audit workspace dependencies and Mach-O linkage")
    p_deps.add_argument("--json-out", type=Path)
    p_deps.add_argument("--md-out", type=Path)

    p_sum = sub.add_parser("summary", help="render a Markdown summary from a saved JSON report")
    p_sum.add_argument("report", type=Path)
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    args = parser.parse_args(argv)
    try:
        if args.command == "collect":
            return cmd_collect(args)
        if args.command == "compare":
            return cmd_compare(args)
        if args.command == "deps":
            return cmd_deps(args)
        if args.command == "summary":
            return cmd_summary(args)
        parser.error(f"unknown command {args.command}")
        return 2
    except (OSError, ValueError, RuntimeError, IncompatibleReports) as error:
        print(f"overdrive: {error}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
