# SPDX-License-Identifier: GPL-3.0-or-later
"""Execution report comparison, earliest divergence detection, and live capture."""

from __future__ import annotations

import json
import os
from pathlib import Path
import subprocess
from typing import Any

from .models import ComparisonResult, DivergencePoint, NormalizedExecutionReport
from .parsers import parse_execution_report, parse_execution_text


def _stage_tuples(report: NormalizedExecutionReport) -> list[tuple[str, bool, str]]:
    return [(s.name, s.completed, s.state) for s in report.stages]


def _service_summary(report: NormalizedExecutionReport) -> list[dict[str, Any]]:
    return [c.to_dict() for c in report.service_calls]


def _shared_service_prefix(
    left: NormalizedExecutionReport, right: NormalizedExecutionReport
) -> int:
    limit = min(len(left.service_calls), len(right.service_calls))
    idx = 0
    while idx < limit:
        if left.service_calls[idx].signature_tuple() != right.service_calls[idx].signature_tuple():
            break
        idx += 1
    return idx


def _is_clean_completion(report: NormalizedExecutionReport) -> bool:
    if report.outcome_kind == "verified":
        return True
    if report.outcome_kind == "guest_exit" and report.guest_status in (None, 0):
        return True
    if report.termination_reason == "ProcessExit(0)" and not report.failure_message:
        return True
    return False


def _compare_stages(
    baseline: NormalizedExecutionReport,
    candidate: NormalizedExecutionReport,
    divergences: list[DivergencePoint],
) -> None:
    b_stages = _stage_tuples(baseline)
    c_stages = _stage_tuples(candidate)
    if b_stages == c_stages:
        return
    common = min(len(b_stages), len(c_stages))
    for i in range(common):
        if b_stages[i] != c_stages[i]:
            divergences.append(
                DivergencePoint(
                    dimension="startup_stages",
                    index=i,
                    description=(
                        f"startup stage[{i}] diverged: baseline={b_stages[i][0]}({b_stages[i][2]}) "
                        f"vs candidate={c_stages[i][0]}({c_stages[i][2]})"
                    ),
                    baseline_value=b_stages[i],
                    candidate_value=c_stages[i],
                )
            )
            return
    if len(b_stages) != len(c_stages):
        extra = c_stages[common:] if len(c_stages) > len(b_stages) else b_stages[common:]
        side = "candidate" if len(c_stages) > len(b_stages) else "baseline"
        divergences.append(
            DivergencePoint(
                dimension="startup_stages",
                index=common,
                description=f"{side} reached additional startup stages starting at index {common}: {extra[0][0]}",
                baseline_value=b_stages[common:] or None,
                candidate_value=c_stages[common:] or None,
            )
        )


def _compare_imports(
    baseline: NormalizedExecutionReport,
    candidate: NormalizedExecutionReport,
    divergences: list[DivergencePoint],
) -> None:
    if baseline.unresolved_imports != candidate.unresolved_imports:
        divergences.append(
            DivergencePoint(
                dimension="unresolved_imports",
                index=None,
                description=(
                    f"unresolved imports changed: baseline={baseline.unresolved_imports} "
                    f"vs candidate={candidate.unresolved_imports}"
                ),
                baseline_value=baseline.unresolved_imports,
                candidate_value=candidate.unresolved_imports,
            )
        )
    if (
        baseline.bound_imports is not None
        and candidate.bound_imports is not None
        and baseline.bound_imports != candidate.bound_imports
    ):
        divergences.append(
            DivergencePoint(
                dimension="bound_imports",
                index=None,
                description=(
                    f"bound import count changed: {baseline.bound_imports} -> {candidate.bound_imports}"
                ),
                baseline_value=baseline.bound_imports,
                candidate_value=candidate.bound_imports,
            )
        )


def _compare_service_calls(
    baseline: NormalizedExecutionReport,
    candidate: NormalizedExecutionReport,
    divergences: list[DivergencePoint],
) -> int:
    shared = _shared_service_prefix(baseline, candidate)
    if shared < min(len(baseline.service_calls), len(candidate.service_calls)):
        b_ev = baseline.service_calls[shared]
        c_ev = candidate.service_calls[shared]
        divergences.append(
            DivergencePoint(
                dimension="service_calls",
                index=shared,
                description=(
                    f"runtime service call[{shared}] diverged: "
                    f"baseline={b_ev.module}!{b_ev.symbol}->{b_ev.result} (rax={b_ev.rax}) vs "
                    f"candidate={c_ev.module}!{c_ev.symbol}->{c_ev.result} (rax={c_ev.rax})"
                ),
                baseline_value=b_ev.to_dict(),
                candidate_value=c_ev.to_dict(),
            )
        )
    elif len(baseline.service_calls) != len(candidate.service_calls):
        shorter = "candidate" if len(candidate.service_calls) < len(baseline.service_calls) else "baseline"
        next_ev = (
            baseline.service_calls[shared]
            if len(baseline.service_calls) > shared
            else candidate.service_calls[shared]
        )
        telemetry_hint = (
            " (service tracing was not emitted on the shorter trace; enable XENORA_SERVICE_TRACE=1 if supported)"
            if shared == 0
            and ((baseline.bound_imports or 0) > 0 or (candidate.bound_imports or 0) > 0)
            else ""
        )
        divergences.append(
            DivergencePoint(
                dimension="service_calls",
                index=shared,
                description=(
                    f"runtime service trace length diverged at call[{shared}] "
                    f"({shorter} stopped at {shared} calls; next expected/observed: "
                    f"{next_ev.module}!{next_ev.symbol}->{next_ev.result}){telemetry_hint}"
                ),
                baseline_value=len(baseline.service_calls),
                candidate_value=len(candidate.service_calls),
            )
        )
    return shared


def _compare_faults_and_rips(
    baseline: NormalizedExecutionReport,
    candidate: NormalizedExecutionReport,
    divergences: list[DivergencePoint],
) -> None:
    b_faults = [f.signature_tuple() for f in baseline.faults]
    c_faults = [f.signature_tuple() for f in candidate.faults]
    if b_faults != c_faults:
        common = min(len(b_faults), len(c_faults))
        div_idx = next((i for i in range(common) if b_faults[i] != c_faults[i]), common)
        b_val = baseline.faults[div_idx].to_dict() if div_idx < len(baseline.faults) else None
        c_val = candidate.faults[div_idx].to_dict() if div_idx < len(candidate.faults) else None
        divergences.append(
            DivergencePoint(
                dimension="faults",
                index=div_idx,
                description=f"guest/SEH fault stream diverged at fault[{div_idx}]: {b_val} vs {c_val}",
                baseline_value=b_val,
                candidate_value=c_val,
            )
        )

    if baseline.rip_sequence != candidate.rip_sequence:
        common = min(len(baseline.rip_sequence), len(candidate.rip_sequence))
        div_idx = next(
            (i for i in range(common) if baseline.rip_sequence[i] != candidate.rip_sequence[i]),
            common,
        )
        b_rip = baseline.rip_sequence[div_idx] if div_idx < len(baseline.rip_sequence) else None
        c_rip = candidate.rip_sequence[div_idx] if div_idx < len(candidate.rip_sequence) else None
        divergences.append(
            DivergencePoint(
                dimension="rip_trajectory",
                index=div_idx,
                description=f"RIP sequence diverged at event[{div_idx}]: baseline={b_rip} vs candidate={c_rip}",
                baseline_value=b_rip,
                candidate_value=c_rip,
            )
        )
    elif baseline.terminal_rip != candidate.terminal_rip:
        divergences.append(
            DivergencePoint(
                dimension="rip_trajectory",
                index=None,
                description=f"terminal RIP diverged: baseline={baseline.terminal_rip} vs candidate={candidate.terminal_rip}",
                baseline_value=baseline.terminal_rip,
                candidate_value=candidate.terminal_rip,
            )
        )


def _compare_counts_and_termination(
    baseline: NormalizedExecutionReport,
    candidate: NormalizedExecutionReport,
    divergences: list[DivergencePoint],
) -> None:
    if baseline.guest_instructions != candidate.guest_instructions:
        delta = (
            None
            if baseline.guest_instructions is None or candidate.guest_instructions is None
            else candidate.guest_instructions - baseline.guest_instructions
        )
        divergences.append(
            DivergencePoint(
                dimension="instruction_count",
                index=None,
                description=(
                    f"guest instruction count changed: {baseline.guest_instructions} -> "
                    f"{candidate.guest_instructions} (delta={delta})"
                ),
                baseline_value=baseline.guest_instructions,
                candidate_value=candidate.guest_instructions,
            )
        )

    b_term = (
        baseline.outcome_kind,
        baseline.termination_reason,
        baseline.guest_status,
        baseline.worker_code,
        baseline.worker_signal,
        baseline.failure_phase,
    )
    c_term = (
        candidate.outcome_kind,
        candidate.termination_reason,
        candidate.guest_status,
        candidate.worker_code,
        candidate.worker_signal,
        candidate.failure_phase,
    )
    if b_term != c_term or baseline.failure_message != candidate.failure_message:
        divergences.append(
            DivergencePoint(
                dimension="termination",
                index=None,
                description=(
                    f"termination diverged: baseline=({baseline.outcome_kind}, {baseline.termination_reason}, "
                    f"guest={baseline.guest_status}) vs candidate=({candidate.outcome_kind}, "
                    f"{candidate.termination_reason}, guest={candidate.guest_status})"
                ),
                baseline_value={
                    "outcome_kind": baseline.outcome_kind,
                    "termination_reason": baseline.termination_reason,
                    "guest_status": baseline.guest_status,
                    "worker_code": baseline.worker_code,
                    "worker_signal": baseline.worker_signal,
                    "failure_phase": baseline.failure_phase,
                    "failure_message": baseline.failure_message,
                },
                candidate_value={
                    "outcome_kind": candidate.outcome_kind,
                    "termination_reason": candidate.termination_reason,
                    "guest_status": candidate.guest_status,
                    "worker_code": candidate.worker_code,
                    "worker_signal": candidate.worker_signal,
                    "failure_phase": candidate.failure_phase,
                    "failure_message": candidate.failure_message,
                },
            )
        )


def compare_executions(
    baseline: NormalizedExecutionReport,
    candidate: NormalizedExecutionReport,
) -> ComparisonResult:
    """Compare two normalized execution reports and pinpoint the earliest divergence."""
    divergences: list[DivergencePoint] = []
    if baseline.source_kind in {"missing_file", "unreadable_file", "empty", "malformed_json"} or (
        candidate.source_kind in {"missing_file", "unreadable_file", "empty", "malformed_json"}
    ):
        divergences.append(
            DivergencePoint(
                dimension="parse_validity",
                index=None,
                description=(
                    f"incomplete/malformed report input: baseline={baseline.source_kind} "
                    f"({baseline.parse_warnings}), candidate={candidate.source_kind} ({candidate.parse_warnings})"
                ),
                baseline_value=baseline.parse_warnings,
                candidate_value=candidate.parse_warnings,
            )
        )

    _compare_stages(baseline, candidate, divergences)
    _compare_imports(baseline, candidate, divergences)
    shared_calls = _compare_service_calls(baseline, candidate, divergences)
    _compare_faults_and_rips(baseline, candidate, divergences)
    _compare_counts_and_termination(baseline, candidate, divergences)

    earliest = divergences[0] if divergences else None
    is_incomplete = bool(
        baseline.source_kind in {"missing_file", "unreadable_file", "empty", "malformed_json"}
        or candidate.source_kind in {"missing_file", "unreadable_file", "empty", "malformed_json"}
    )
    status = "incomplete" if is_incomplete else ("identical" if not divergences else "diverged")

    base_ok = _is_clean_completion(baseline)
    cand_ok = _is_clean_completion(candidate)
    regression = bool(
        (base_ok and not cand_ok)
        or (len(candidate.unresolved_imports) > len(baseline.unresolved_imports))
        or (len(candidate.faults) > len(baseline.faults) and not cand_ok)
        or (candidate.worker_signal is not None and baseline.worker_signal is None)
    )

    instr_delta = (
        None
        if baseline.guest_instructions is None or candidate.guest_instructions is None
        else candidate.guest_instructions - baseline.guest_instructions
    )

    summary = {
        "instruction_delta": instr_delta,
        "shared_service_call_prefix": shared_calls,
        "service_call_delta": len(candidate.service_calls) - len(baseline.service_calls),
        "fault_delta": len(candidate.faults) - len(baseline.faults),
        "same_termination": (
            baseline.outcome_kind == candidate.outcome_kind
            and baseline.termination_reason == candidate.termination_reason
            and baseline.guest_status == candidate.guest_status
        ),
        "same_terminal_rip": baseline.terminal_rip == candidate.terminal_rip,
        "rip_sequence_match": baseline.rip_sequence == candidate.rip_sequence,
        "total_divergences": len(divergences),
    }

    return ComparisonResult(
        schema_version=1,
        status=status,
        regression_detected=regression,
        baseline={
            "build_label": baseline.build_label,
            "commit": baseline.commit,
            "target": baseline.target,
            "source_kind": baseline.source_kind,
            "guest_instructions": baseline.guest_instructions,
            "termination_reason": baseline.termination_reason,
            "outcome_kind": baseline.outcome_kind,
            "guest_status": baseline.guest_status,
            "worker_code": baseline.worker_code,
            "entry_va": baseline.entry_va,
            "terminal_rip": baseline.terminal_rip,
            "last_completed_stage": baseline.last_completed_stage,
            "service_call_count": len(baseline.service_calls),
            "unresolved_imports": baseline.unresolved_imports,
        },
        candidate={
            "build_label": candidate.build_label,
            "commit": candidate.commit,
            "target": candidate.target,
            "source_kind": candidate.source_kind,
            "guest_instructions": candidate.guest_instructions,
            "termination_reason": candidate.termination_reason,
            "outcome_kind": candidate.outcome_kind,
            "guest_status": candidate.guest_status,
            "worker_code": candidate.worker_code,
            "entry_va": candidate.entry_va,
            "terminal_rip": candidate.terminal_rip,
            "last_completed_stage": candidate.last_completed_stage,
            "service_call_count": len(candidate.service_calls),
            "unresolved_imports": candidate.unresolved_imports,
        },
        earliest_divergence=earliest,
        divergences=divergences,
        summary=summary,
    )


def load_execution_report(
    path: Path,
    *,
    build_label: str = "unknown",
    commit: str | None = None,
    target: str | None = None,
) -> NormalizedExecutionReport:
    """Load an execution trace/startup report or historical JSON snapshot from disk."""
    return parse_execution_report(path, build_label=build_label, commit=commit, target=target)


def save_snapshot(report: NormalizedExecutionReport, out_path: Path) -> None:
    """Persist a NormalizedExecutionReport as deterministic JSON for historical comparison."""
    out_path.parent.mkdir(parents=True, exist_ok=True)
    out_path.write_text(json.dumps(report.to_dict(), indent=2, sort_keys=True) + "\n", encoding="utf-8")


def run_xenora_capture(
    xenora_bin: Path,
    pe_path: Path,
    *,
    build_label: str,
    commit: str | None = None,
    packages: list[Path] | None = None,
    max_steps: int | None = None,
    wall_seconds: int = 30,
    enable_service_trace: bool = True,
    enable_fault_trace: bool = True,
    enable_exception_trace: bool = False,
) -> NormalizedExecutionReport:
    """Execute a Xenora binary with trace & startup-report flags and parse the full capture."""
    cmd = [
        str(xenora_bin),
        "run",
        "--pe",
        str(pe_path),
        "--experimental",
        "--trace",
        "--startup-report",
        "--wall-seconds",
        str(wall_seconds),
    ]
    if max_steps is not None:
        cmd.extend(["--max-steps", str(max_steps)])
    for pkg in packages or []:
        cmd.extend(["--package", str(pkg)])

    env = dict(os.environ)
    env.setdefault("MTL_DEBUG_LAYER", "0")
    env.setdefault("MTL_SHADER_VALIDATION", "0")
    if enable_service_trace:
        env["XENORA_SERVICE_TRACE"] = "1"
    if enable_fault_trace:
        env["XENORA_FAULT_TRACE"] = "1"
    if enable_exception_trace:
        env["XENORA_EXCEPTION_TRACE"] = "1"

    try:
        proc = subprocess.run(
            cmd,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            text=True,
            errors="replace",
            env=env,
            timeout=wall_seconds + 15,
            check=False,
        )
    except (OSError, subprocess.TimeoutExpired) as exc:
        return NormalizedExecutionReport(
            source_kind="capture_error",
            build_label=build_label,
            commit=commit,
            target=pe_path.name,
            failure_phase="harness",
            failure_message=str(exc),
            parse_warnings=[str(exc)],
        )

    combined = "\n".join(part for part in (proc.stdout, proc.stderr) if part)
    rep = parse_execution_text(combined, build_label=build_label, commit=commit, target=pe_path.name)
    rep.metadata["host_returncode"] = proc.returncode
    return rep
