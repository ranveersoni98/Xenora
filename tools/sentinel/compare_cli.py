#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""CLI entry point for Phase 1 execution comparison & historical snapshotting."""

from __future__ import annotations

import argparse
from pathlib import Path
import sys

TOOLS_SENTINEL = Path(__file__).resolve().parent
if str(TOOLS_SENTINEL) not in sys.path:
    sys.path.insert(0, str(TOOLS_SENTINEL))

from xenora_sentinel.compare import (
    compare_executions,
    load_execution_report,
    run_xenora_capture,
    save_snapshot,
)
from xenora_sentinel.compare_report import format_comparison_json, format_comparison_markdown


def _write_outputs(json_text: str, md_text: str, json_out: Path | None, md_out: Path | None) -> None:
    if json_out is not None:
        json_out.parent.mkdir(parents=True, exist_ok=True)
        json_out.write_text(json_text + "\n", encoding="utf-8")
    if md_out is not None:
        md_out.parent.mkdir(parents=True, exist_ok=True)
        md_out.write_text(md_text, encoding="utf-8")
    if json_out is None and md_out is None:
        sys.stdout.write(md_text)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_cmp = sub.add_parser("compare", help="compare two execution log/JSON/snapshot files")
    p_cmp.add_argument("baseline", type=Path)
    p_cmp.add_argument("candidate", type=Path)
    p_cmp.add_argument("--baseline-label", default="baseline")
    p_cmp.add_argument("--candidate-label", default="candidate")
    p_cmp.add_argument("--baseline-commit", default=None)
    p_cmp.add_argument("--candidate-commit", default=None)
    p_cmp.add_argument("--json-out", type=Path, default=None)
    p_cmp.add_argument("--md-out", type=Path, default=None)
    p_cmp.add_argument("--fail-on-regression", action="store_true")

    p_snap = sub.add_parser("snapshot", help="normalize a report into a reusable historical JSON snapshot")
    p_snap.add_argument("input", type=Path)
    p_snap.add_argument("--out", type=Path, required=True)
    p_snap.add_argument("--label", default="historical")
    p_snap.add_argument("--commit", default=None)
    p_snap.add_argument("--target", default=None)

    p_run = sub.add_parser("run-compare", help="run two Xenora binaries on a PE and compare execution")
    p_run.add_argument("--pe", type=Path, required=True)
    p_run.add_argument("--baseline-bin", type=Path, required=True)
    p_run.add_argument("--candidate-bin", type=Path, required=True)
    p_run.add_argument("--package", type=Path, action="append", default=[])
    p_run.add_argument("--max-steps", type=int, default=None)
    p_run.add_argument("--json-out", type=Path, default=None)
    p_run.add_argument("--md-out", type=Path, default=None)
    p_run.add_argument("--save-baseline-snapshot", type=Path, default=None)
    p_run.add_argument("--save-candidate-snapshot", type=Path, default=None)
    p_run.add_argument("--fail-on-regression", action="store_true")

    args = parser.parse_args(argv)
    if args.command == "snapshot":
        rep = load_execution_report(
            args.input,
            build_label=args.label,
            commit=args.commit,
            target=args.target,
        )
        save_snapshot(rep, args.out)
        print(f"wrote snapshot: {args.out} (kind={rep.source_kind}, steps={rep.guest_instructions})")
        return 0

    if args.command == "compare":
        base = load_execution_report(
            args.baseline, build_label=args.baseline_label, commit=args.baseline_commit
        )
        cand = load_execution_report(
            args.candidate, build_label=args.candidate_label, commit=args.candidate_commit
        )
        result = compare_executions(base, cand)
    else:
        base = run_xenora_capture(
            args.baseline_bin,
            args.pe,
            build_label="baseline-bin",
            packages=args.package,
            max_steps=args.max_steps,
        )
        cand = run_xenora_capture(
            args.candidate_bin,
            args.pe,
            build_label="candidate-bin",
            packages=args.package,
            max_steps=args.max_steps,
        )
        if args.save_baseline_snapshot:
            save_snapshot(base, args.save_baseline_snapshot)
        if args.save_candidate_snapshot:
            save_snapshot(cand, args.save_candidate_snapshot)
        result = compare_executions(base, cand)

    _write_outputs(
        format_comparison_json(result),
        format_comparison_markdown(result),
        args.json_out,
        args.md_out,
    )
    if args.fail_on_regression and result.regression_detected:
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
