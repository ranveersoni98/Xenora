# SPDX-License-Identifier: GPL-3.0-or-later
"""Resilient parsers for Xenora trace logs, startup reports, XTRE summaries, and snapshots."""

from __future__ import annotations

import json
from pathlib import Path
import re
from typing import Any

from .models import (
    FaultEvent,
    NormalizedExecutionReport,
    ServiceCallEvent,
    StartupStageRecord,
)

_PROGRAM_RE = re.compile(r"^trace program=(\S+)")
_PACKAGE_RE = re.compile(r"^trace package modules=(\d+) entry=(\S+)")
_STAGE_MAPPED_RE = re.compile(r"^trace stage=mapped base=(\S+) entry_va=(\S+)")
_STAGE_IMPORTS_RE = re.compile(r"^trace stage=imports_bound bound_imports=(\d+)")
_STAGE_TLS_RE = re.compile(r"^trace stage=tls_completed tls_callbacks=(\d+) native_steps=(\d+)")
_STAGE_ENTERING_RE = re.compile(r"^trace stage=entering rip=(\S+)")
_STAGE_EXIT_RE = re.compile(r"^trace stage=exit entry_steps=(\d+) exit=(.+)$")
_STAGE_GENERIC_RE = re.compile(r"^trace stage=(\S+)")
_TRACE_IMPORT_RE = re.compile(r"^trace import=([^\s!]+)!(\S+)(?:\s+(.*))?$")
_SVC_ENTER_RE = re.compile(r"^\[service-enter\]\s+module=(\S+)\s+symbol=(.+?)\s+status=(\S+)$")
_SVC_LEAVE_RE = re.compile(r"^\[service-leave\]\s+result=(.+?)\s+rax=(\S+)$")
_GUEST_FAULT_RE = re.compile(r"^\[guest-fault\]\s+phase=(\S+)\s+reason=(.+?)\s+rip=(\S+)$")
_SEH_FRAME_RE = re.compile(r"^\[seh-frame\]\s+frame=(\d+)\s+rip=(\S+)\s+rsp=(\S+)\s+next_rip=(\S+)\s+handler=(.+)$")
_SEH_DEFAULT_RE = re.compile(r"^\[seh-default\]\s+code=(\S+)\s+origin=(\S+)\s+frames=(\d+)$")
_RUN_FAILED_RE = re.compile(r"^run failed:\s*(.+)$")
_STOPPED_STEPS_RE = re.compile(r"the program stopped without exiting after (\d+) entry steps:\s*(.+)$")
_UNRESOLVED_IMPORT_RE = re.compile(r"unresolved import dependency:\s*([^\s!]+!\S+)")
_FINAL_RIP_KV_RE = re.compile(r"\brip=(0x[0-9a-fA-F]+|[0-9a-fA-F]+)\b")
_TRAILING_RAX_RE = re.compile(r"^(.*?)\s+rax=(0x[0-9a-fA-F]+)\s*$")


def normalize_hex_addr(value: str | int | None) -> str | None:
    """Canonicalize integer/hex RIP strings without fabricating missing addresses."""
    if value is None:
        return None
    if isinstance(value, int):
        return hex(value)
    text = str(value).strip()
    if not text or text.lower() in {"none", "null", "unknown"}:
        return None
    try:
        return hex(int(text, 16) if text.lower().startswith("0x") else int(text, 10))
    except ValueError:
        return text


def _clean_symbol_repr(raw: str) -> str:
    text = raw.strip()
    m = re.match(r'^Name\("(.*)"\)$', text)
    if m:
        return m.group(1)
    m_ord = re.match(r"^Ordinal\((\d+)\)$", text)
    if m_ord:
        return f"#{m_ord.group(1)}"
    return text.strip('"')


def _stage_list_from_startup_json(doc: dict[str, Any]) -> tuple[list[StartupStageRecord], str | None]:
    stages: list[StartupStageRecord] = []
    events = doc.get("events")
    if isinstance(events, list):
        for ev in events:
            if isinstance(ev, dict) and "stage" in ev:
                stages.append(
                    StartupStageRecord(
                        name=str(ev["stage"]),
                        completed=bool(ev.get("completed", False)),
                        state="observed_completed" if ev.get("completed") else "observed_incomplete",
                    )
                )
    last_stage = doc.get("last_completed_stage")
    return stages, (None if last_stage is None else str(last_stage))


def _apply_startup_json(report: NormalizedExecutionReport, doc: dict[str, Any]) -> None:
    stages, last_stage = _stage_list_from_startup_json(doc)
    if stages:
        report.stages = stages
    if last_stage is not None:
        report.last_completed_stage = last_stage
    outcome = doc.get("outcome")
    if isinstance(outcome, dict):
        if outcome.get("kind") is not None:
            report.outcome_kind = str(outcome["kind"])
        if outcome.get("guest_status") is not None:
            report.guest_status = int(outcome["guest_status"])
        if outcome.get("worker_code") is not None:
            report.worker_code = int(outcome["worker_code"])
        if outcome.get("worker_signal") is not None:
            report.worker_signal = int(outcome["worker_signal"])
        if outcome.get("phase") is not None:
            report.failure_phase = str(outcome["phase"])
        if outcome.get("message") is not None:
            msg = str(outcome["message"])
            report.failure_message = msg
            if m_unres := _UNRESOLVED_IMPORT_RE.search(msg):
                sym = m_unres.group(1)
                if sym not in report.unresolved_imports:
                    report.unresolved_imports.append(sym)
            if report.guest_instructions is None:
                if m_steps := _STOPPED_STEPS_RE.search(msg):
                    report.guest_instructions = int(m_steps.group(1))
                    report.termination_reason = report.termination_reason or m_steps.group(2).strip()
        if outcome.get("exit_reason") is not None and report.termination_reason is None:
            report.termination_reason = str(outcome["exit_reason"])
        if outcome.get("exit_status") is not None and report.guest_status is None:
            report.guest_status = int(outcome["exit_status"])
    protocol = doc.get("protocol")
    if protocol in {"truncated", "malformed"}:
        report.parse_warnings.append(f"startup diagnostic protocol was {protocol}")


def _apply_session_compat_json(report: NormalizedExecutionReport, doc: dict[str, Any]) -> None:
    if doc.get("application") is not None and report.target is None:
        report.target = str(doc["application"])
    if doc.get("graphics_backend") is not None:
        report.metadata["graphics_backend"] = str(doc["graphics_backend"])
    raw_stages = doc.get("stages")
    if isinstance(raw_stages, list) and not report.stages:
        converted: list[StartupStageRecord] = []
        last_completed: str | None = None
        for entry in raw_stages:
            if not isinstance(entry, dict):
                continue
            state = str(entry.get("state", "not_observed"))
            detail = None if entry.get("detail") is None else str(entry.get("detail"))
            cat = str(entry.get("category", "unknown"))
            if state == "not_observed":
                continue
            completed = state == "observed_completed"
            stage_name = detail if detail and state in {"observed_completed", "observed_incomplete"} else cat
            converted.append(
                StartupStageRecord(
                    name=stage_name,
                    completed=completed,
                    state=state,
                    detail=detail,
                )
            )
            if completed:
                last_completed = stage_name
        if converted:
            report.stages = converted
        if report.last_completed_stage is None and last_completed is not None:
            report.last_completed_stage = last_completed
    _apply_startup_json(report, {"outcome": doc.get("outcome"), "protocol": doc.get("protocol")})


def _apply_xtre_json(report: NormalizedExecutionReport, doc: dict[str, Any]) -> None:
    report.source_kind = "xtre_startup_json"
    report.target = str(doc.get("application", report.target or "unknown"))
    if isinstance(doc.get("instructions"), int):
        report.guest_instructions = doc["instructions"]
    if doc.get("exit_reason") is not None:
        report.termination_reason = str(doc["exit_reason"])
    if doc.get("exit_status") is not None:
        report.guest_status = int(doc["exit_status"])
    if doc.get("bound_imports") is not None:
        report.bound_imports = int(doc["bound_imports"])
    if isinstance(doc.get("milestones"), str) and doc["milestones"]:
        stages: list[StartupStageRecord] = []
        for item in doc["milestones"].split(","):
            name = item.strip()
            if name:
                stages.append(StartupStageRecord(name=name, completed=(name != "entering")))
        if stages:
            report.stages = stages
            completed = [s.name for s in stages if s.completed]
            report.last_completed_stage = completed[-1] if completed else None
    rip_val = normalize_hex_addr(doc.get("terminal_rip") or doc.get("rip"))
    if rip_val is not None:
        report.terminal_rip = rip_val
        report.rip_sequence.append(["terminal_rip", rip_val])
    if doc.get("stderr"):
        sub = parse_execution_text(str(doc["stderr"]), build_label=report.build_label, commit=report.commit, target=report.target)
        if sub.service_calls and not report.service_calls:
            report.service_calls = sub.service_calls
        if sub.faults and not report.faults:
            report.faults = sub.faults


def parse_execution_text(
    text: str,
    *,
    build_label: str = "unknown",
    commit: str | None = None,
    target: str | None = None,
) -> NormalizedExecutionReport:
    """Parse raw Xenora CLI/trace/startup output or JSON document into NormalizedExecutionReport."""
    report = NormalizedExecutionReport(
        source_kind="text_log",
        build_label=build_label,
        commit=commit,
        target=target,
    )
    if not text or not text.strip():
        report.source_kind = "empty"
        report.parse_warnings.append("empty execution output")
        return report

    stripped = text.strip()
    if stripped.startswith("{"):
        try:
            doc = json.loads(stripped)
        except json.JSONDecodeError as exc:
            report.source_kind = "malformed_json"
            report.parse_warnings.append(f"malformed JSON input: {exc}")
            return report
        return parse_execution_dict(doc, build_label=build_label, commit=commit, target=target)

    stage_records: list[StartupStageRecord] = []
    pending_service: dict[str, Any] | None = None
    saw_startup_json = False
    saw_compat_json = False
    saw_trace_line = False

    for line_no, raw_line in enumerate(text.splitlines(), 1):
        line = raw_line.strip()
        if not line:
            continue

        if line.startswith("xenora-startup "):
            payload = line[len("xenora-startup ") :].strip()
            try:
                doc = json.loads(payload)
                if isinstance(doc, dict):
                    _apply_startup_json(report, doc)
                    saw_startup_json = True
                else:
                    report.parse_warnings.append(f"line {line_no}: xenora-startup payload is not an object")
            except json.JSONDecodeError as exc:
                report.parse_warnings.append(f"line {line_no}: truncated/malformed xenora-startup JSON: {exc}")
            continue

        if line.startswith("xenora-session-compat "):
            payload = line[len("xenora-session-compat ") :].strip()
            try:
                doc = json.loads(payload)
                if isinstance(doc, dict):
                    _apply_session_compat_json(report, doc)
                    saw_compat_json = True
                else:
                    report.parse_warnings.append(f"line {line_no}: xenora-session-compat payload is not an object")
            except json.JSONDecodeError as exc:
                report.parse_warnings.append(f"line {line_no}: truncated/malformed xenora-session-compat JSON: {exc}")
            continue

        if m := _PROGRAM_RE.match(line):
            saw_trace_line = True
            if report.target is None:
                report.target = m.group(1)
            continue

        if m := _PACKAGE_RE.match(line):
            saw_trace_line = True
            report.metadata["package_modules"] = int(m.group(1))
            if report.target is None:
                report.target = m.group(2)
            continue

        if m := _STAGE_MAPPED_RE.match(line):
            saw_trace_line = True
            report.metadata["image_base"] = normalize_hex_addr(m.group(1))
            eva = normalize_hex_addr(m.group(2))
            report.entry_va = eva
            if eva:
                report.rip_sequence.append(["entry_va", eva])
            stage_records.append(StartupStageRecord(name="mapped", completed=True))
            continue

        if m := _STAGE_IMPORTS_RE.match(line):
            saw_trace_line = True
            report.bound_imports = int(m.group(1))
            stage_records.append(StartupStageRecord(name="imports_bound", completed=True))
            continue

        if m := _STAGE_TLS_RE.match(line):
            saw_trace_line = True
            report.metadata["tls_callbacks"] = int(m.group(1))
            report.metadata["tls_native_steps"] = int(m.group(2))
            stage_records.append(StartupStageRecord(name="tls_completed", completed=True))
            continue

        if m := _STAGE_ENTERING_RE.match(line):
            saw_trace_line = True
            rip = normalize_hex_addr(m.group(1))
            if rip:
                report.rip_sequence.append(["entering", rip])
            stage_records.append(StartupStageRecord(name="entry_started", completed=False))
            continue

        if m := _STAGE_EXIT_RE.match(line):
            saw_trace_line = True
            report.guest_instructions = int(m.group(1))
            exit_part = m.group(2).strip()
            if m_rax := _TRAILING_RAX_RE.match(exit_part):
                exit_part = m_rax.group(1).strip()
                report.metadata["final_rax"] = normalize_hex_addr(m_rax.group(2))
            report.termination_reason = exit_part
            m_proc = re.match(r"^ProcessExit\((\d+)\)$", exit_part)
            if m_proc and report.guest_status is None:
                report.guest_status = int(m_proc.group(1))
            stage_records.append(StartupStageRecord(name="exit", completed=True, detail=exit_part))
            continue

        if m := _STAGE_GENERIC_RE.match(line):
            saw_trace_line = True
            st = m.group(1)
            if st == "entry":
                stage_records.append(StartupStageRecord(name="entry_started", completed=False))
            elif st in {"parsed", "relocated", "framebuffer", "framebuffer_verified"}:
                norm_name = "framebuffer_verified" if st == "framebuffer" else st
                stage_records.append(StartupStageRecord(name=norm_name, completed=True))
            else:
                stage_records.append(StartupStageRecord(name=st, completed=True))
            continue

        if m := _TRACE_IMPORT_RE.match(line):
            saw_trace_line = True
            if pending_service is not None:
                report.service_calls.append(
                    ServiceCallEvent(
                        index=len(report.service_calls),
                        module=pending_service["module"],
                        symbol=pending_service["symbol"],
                        status=pending_service["status"],
                        line_number=pending_service["line_number"],
                    )
                )
                pending_service = None
            report.service_calls.append(
                ServiceCallEvent(
                    index=len(report.service_calls),
                    module=m.group(1),
                    symbol=m.group(2),
                    status="trace_import",
                    line_number=line_no,
                )
            )
            continue

        if m := _SVC_ENTER_RE.match(line):
            if pending_service is not None:
                report.service_calls.append(
                    ServiceCallEvent(
                        index=len(report.service_calls),
                        module=pending_service["module"],
                        symbol=pending_service["symbol"],
                        status=pending_service["status"],
                        result="<incomplete-no-leave>",
                        line_number=pending_service["line_number"],
                    )
                )
            pending_service = {
                "module": m.group(1),
                "symbol": _clean_symbol_repr(m.group(2)),
                "status": m.group(3),
                "line_number": line_no,
            }
            continue

        if m := _SVC_LEAVE_RE.match(line):
            rax = normalize_hex_addr(m.group(2))
            if pending_service is not None:
                report.service_calls.append(
                    ServiceCallEvent(
                        index=len(report.service_calls),
                        module=pending_service["module"],
                        symbol=pending_service["symbol"],
                        status=pending_service["status"],
                        result=m.group(1).strip(),
                        rax=rax,
                        line_number=pending_service["line_number"],
                    )
                )
                pending_service = None
            else:
                report.parse_warnings.append(f"line {line_no}: orphan [service-leave] without matching [service-enter]")
            continue

        if m := _GUEST_FAULT_RE.match(line):
            rip = normalize_hex_addr(m.group(3))
            phase = f"fault_{m.group(1)}"
            report.faults.append(FaultEvent(phase=phase, reason=m.group(2).strip(), rip=rip, line_number=line_no, raw=line))
            if rip:
                report.rip_sequence.append([phase, rip])
                report.terminal_rip = rip
            continue

        if m := _SEH_FRAME_RE.match(line):
            rip = normalize_hex_addr(m.group(2))
            if rip:
                report.rip_sequence.append(["seh_frame", rip])
            report.faults.append(
                FaultEvent(
                    phase="seh_frame",
                    reason=f"frame={m.group(1)} handler={m.group(5).strip()}",
                    rip=rip,
                    line_number=line_no,
                    raw=line,
                )
            )
            continue

        if m := _SEH_DEFAULT_RE.match(line):
            rip = normalize_hex_addr(m.group(2))
            if rip:
                report.rip_sequence.append(["seh_default", rip])
                report.terminal_rip = rip
            report.faults.append(
                FaultEvent(
                    phase="seh_default",
                    reason=f"code={m.group(1)}",
                    rip=rip,
                    line_number=line_no,
                    raw=line,
                )
            )
            continue

        if m := _RUN_FAILED_RE.match(line):
            msg = m.group(1).strip()
            if report.failure_message is None:
                report.failure_message = msg
            if m_unres := _UNRESOLVED_IMPORT_RE.search(msg):
                sym = m_unres.group(1)
                if sym not in report.unresolved_imports:
                    report.unresolved_imports.append(sym)
            if report.guest_instructions is None:
                if m_steps := _STOPPED_STEPS_RE.search(msg):
                    report.guest_instructions = int(m_steps.group(1))
                    if report.termination_reason is None:
                        report.termination_reason = m_steps.group(2).strip()
            if report.terminal_rip is None:
                if m_rip := _FINAL_RIP_KV_RE.search(msg):
                    rip = normalize_hex_addr(m_rip.group(1))
                    if rip:
                        report.terminal_rip = rip
                        report.rip_sequence.append(["failure_rip", rip])
            continue

    if pending_service is not None:
        report.service_calls.append(
            ServiceCallEvent(
                index=len(report.service_calls),
                module=pending_service["module"],
                symbol=pending_service["symbol"],
                status=pending_service["status"],
                result="<incomplete-no-leave>",
                line_number=pending_service["line_number"],
            )
        )
        report.parse_warnings.append("trailing [service-enter] had no matching [service-leave]")

    if not report.stages and stage_records:
        report.stages = stage_records
    if report.last_completed_stage is None and report.stages:
        completed = [s.name for s in report.stages if s.completed]
        if completed:
            report.last_completed_stage = completed[-1]

    if report.terminal_rip is None and report.entry_va is not None and not report.faults:
        report.terminal_rip = report.entry_va

    if saw_startup_json or saw_compat_json:
        report.source_kind = "cli_trace_and_startup" if saw_trace_line else "startup_json"
    elif saw_trace_line:
        report.source_kind = "cli_trace"
    elif report.service_calls or report.faults or report.failure_message:
        report.source_kind = "diagnostic_text"
    else:
        report.source_kind = "unrecognized_text"
        report.parse_warnings.append("no recognizable Xenora trace or startup markers found")

    if report.outcome_kind is None:
        if report.guest_status is not None and not report.failure_message:
            report.outcome_kind = "guest_exit"
        elif report.failure_message:
            report.outcome_kind = "known_failure"

    return report


def parse_execution_dict(
    doc: Any,
    *,
    build_label: str = "unknown",
    commit: str | None = None,
    target: str | None = None,
) -> NormalizedExecutionReport:
    """Parse a JSON object representing a Xenora execution/startup/snapshot report."""
    if not isinstance(doc, dict):
        return NormalizedExecutionReport(
            source_kind="malformed_json",
            build_label=build_label,
            commit=commit,
            target=target,
            parse_warnings=["JSON root is not an object"],
        )

    if doc.get("kind") == "sentinel_execution_snapshot":
        rep = NormalizedExecutionReport.from_dict(doc)
        if build_label != "unknown":
            rep.build_label = build_label
        if commit is not None:
            rep.commit = commit
        if target is not None:
            rep.target = target
        return rep

    report = NormalizedExecutionReport(
        build_label=build_label,
        commit=commit,
        target=target,
    )
    if doc.get("kind") == "session_compatibility_report":
        report.source_kind = "session_compat_json"
        _apply_session_compat_json(report, doc)
        return report

    if "events" in doc and "outcome" in doc:
        report.source_kind = "xenora_startup_json"
        _apply_startup_json(report, doc)
        return report

    if "application" in doc and "milestones" in doc:
        _apply_xtre_json(report, doc)
        return report

    # Generic fallback for partial/historical execution JSON dictionaries.
    report.source_kind = "historical_json"
    if doc.get("target") or doc.get("program"):
        report.target = str(doc.get("target") or doc.get("program"))
    steps = doc.get("guest_instructions", doc.get("entry_steps", doc.get("instructions")))
    if isinstance(steps, int):
        report.guest_instructions = steps
    if doc.get("termination_reason") or doc.get("exit_reason"):
        report.termination_reason = str(doc.get("termination_reason") or doc.get("exit_reason"))
    rip = normalize_hex_addr(doc.get("terminal_rip") or doc.get("rip") or doc.get("fault_rip"))
    if rip:
        report.terminal_rip = rip
        report.rip_sequence.append(["terminal_rip", rip])
    if report.guest_instructions is None and report.termination_reason is None and not report.parse_warnings:
        report.parse_warnings.append("historical JSON object omitted instruction count and termination reason")
    return report


def parse_execution_report(
    source: str | Path | dict[str, Any],
    *,
    build_label: str = "unknown",
    commit: str | None = None,
    target: str | None = None,
) -> NormalizedExecutionReport:
    """Load and parse a file path, raw text, or JSON dict safely."""
    if isinstance(source, dict):
        return parse_execution_dict(source, build_label=build_label, commit=commit, target=target)
    if isinstance(source, Path):
        if not source.exists():
            return NormalizedExecutionReport(
                source_kind="missing_file",
                build_label=build_label,
                commit=commit,
                target=target,
                parse_warnings=[f"missing report file: {source}"],
            )
        try:
            content = source.read_text(encoding="utf-8", errors="replace")
        except OSError as exc:
            return NormalizedExecutionReport(
                source_kind="unreadable_file",
                build_label=build_label,
                commit=commit,
                target=target,
                parse_warnings=[f"could not read report file {source}: {exc}"],
            )
        return parse_execution_text(content, build_label=build_label, commit=commit, target=target)
    return parse_execution_text(str(source), build_label=build_label, commit=commit, target=target)
