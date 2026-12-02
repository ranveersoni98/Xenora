#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Operation SENTINEL Phase 4: standalone dependency-free HTML compatibility dashboard."""

from __future__ import annotations

import argparse
import csv
from dataclasses import asdict, dataclass, field
from datetime import datetime, timezone
import html
import json
from pathlib import Path
import re
import sys
from typing import Any

CANONICAL_STAGES = (
    "parsed",
    "mapped",
    "relocated",
    "imports_bound",
    "tls_completed",
    "entry_started",
    "entry_returned",
    "framebuffer_verified",
    "exit",
)

_UNRESOLVED_RE = re.compile(r"unresolved import dependency:\s*([^\s!]+![^\s\"',}\]]+)", re.I)
_ILLEGAL_RE = re.compile(
    r"(?:IllegalInstruction\(([^)]+)\)|illegal or unsupported opcode:\s*(0x[0-9a-fA-F]+|\d+))",
    re.I,
)
_STEPS_RE = re.compile(r"^trace stage=exit entry_steps=(\d+) exit=(.+)$", re.M)
_STOPPED_RE = re.compile(r"the program stopped without exiting after (\d+) entry steps:\s*(.+)$", re.M)
_STAGE_LINE_RE = re.compile(r"^trace stage=([a-z_]+)\b", re.M)
_TRAILING_RAX_RE = re.compile(r"^(.*?)\s+rax=0x[0-9a-fA-F]+\s*$")


@dataclass
class TargetStatusRecord:
    """Single target/run state rendered inside the compatibility dashboard."""

    series: str
    target: str
    source: str
    status: str  # "pass" | "failed" | "partial" | "malformed" | "static_only"
    guest_instructions: int | None = None
    termination_reason: str | None = None
    last_completed_stage: str | None = None
    stage_states: dict[str, str] = field(default_factory=dict)
    unresolved_imports: list[str] = field(default_factory=list)
    unsupported_ops: list[str] = field(default_factory=list)
    unsupported_capabilities: list[str] = field(default_factory=list)
    failure_message: str | None = None
    warnings: list[str] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


def _stage_map_from_startup(doc: dict[str, Any]) -> tuple[dict[str, str], str | None]:
    states: dict[str, str] = {}
    for ev in doc.get("events", []):
        if isinstance(ev, dict) and "stage" in ev:
            st = str(ev["stage"])
            states[st] = "completed" if ev.get("completed") else "incomplete"
    last = doc.get("last_completed_stage")
    return states, (None if last is None else str(last))


def _stage_map_from_compat(doc: dict[str, Any]) -> tuple[dict[str, str], str | None]:
    states: dict[str, str] = {}
    last: str | None = None
    for s in doc.get("stages", []):
        if not isinstance(s, dict):
            continue
        state = str(s.get("state", "not_observed"))
        detail = s.get("detail")
        cat = str(s.get("category", "unknown"))
        key = str(detail) if detail and state in {"observed_completed", "observed_incomplete"} else cat
        if state == "observed_completed":
            states[key] = "completed"
            last = key
        elif state == "observed_incomplete":
            states[key] = "incomplete"
        elif state == "unsupported":
            states[cat] = "unsupported"
        else:
            states.setdefault(cat, "not_observed")
    return states, last


def _parse_single_json(
    doc: Any, *, series: str, source_name: str
) -> tuple[list[TargetStatusRecord], list[dict[str, Any]], list[dict[str, Any]]]:
    records: list[TargetStatusRecord] = []
    comparisons: list[dict[str, Any]] = []
    bisections: list[dict[str, Any]] = []

    if not isinstance(doc, dict):
        records.append(
            TargetStatusRecord(
                series=series,
                target=Path(source_name).stem,
                source=source_name,
                status="malformed",
                failure_message="JSON root is not an object",
                warnings=["malformed_json_root"],
            )
        )
        return records, comparisons, bisections

    kind = doc.get("kind")
    if kind == "sentinel_execution_comparison":
        comparisons.append(doc)
        return records, comparisons, bisections

    if kind == "sentinel_bisection_result":
        bisections.append(doc)
        return records, comparisons, bisections

    if kind == "sentinel_execution_snapshot":
        outcome = doc.get("outcome_kind")
        term = doc.get("termination_reason")
        gs = doc.get("guest_status")
        is_ok = outcome == "verified" or (outcome == "guest_exit" and gs in (None, 0)) or (
            term == "ProcessExit(0)" and not doc.get("failure_message")
        )
        st_map: dict[str, str] = {}
        for s in doc.get("stages", []):
            if isinstance(s, dict) and "name" in s:
                st_map[str(s["name"])] = "completed" if s.get("completed") else "incomplete"
        records.append(
            TargetStatusRecord(
                series=series,
                target=str(doc.get("target") or Path(source_name).stem),
                source=source_name,
                status="pass" if is_ok else "failed",
                guest_instructions=doc.get("guest_instructions"),
                termination_reason=term,
                last_completed_stage=doc.get("last_completed_stage"),
                stage_states=st_map,
                unresolved_imports=list(doc.get("unresolved_imports", [])),
                failure_message=doc.get("failure_message"),
                warnings=list(doc.get("parse_warnings", [])),
            )
        )
        return records, comparisons, bisections

    if "outcome" in doc and ("events" in doc or kind == "session_compatibility_report"):
        outcome = doc.get("outcome") or {}
        if not isinstance(outcome, dict):
            outcome = {}
        okind = str(outcome.get("kind", "unknown"))
        msg = outcome.get("message")
        gs = outcome.get("guest_status")
        if okind == "verified" or (okind == "guest_exit" and gs in (None, 0)):
            status = "pass"
        elif okind in {"wall_timeout", "unknown_worker_termination"}:
            status = "partial"
        else:
            status = "failed"
        st_map, last_stage = (
            _stage_map_from_compat(doc)
            if kind == "session_compatibility_report"
            else _stage_map_from_startup(doc)
        )
        unres = [m.group(1) for m in _UNRESOLVED_RE.finditer(str(msg or ""))]
        unsup = [
            (m.group(1) or m.group(2)).strip()
            for m in _ILLEGAL_RE.finditer(str(msg or ""))
            if (m.group(1) or m.group(2))
        ]
        records.append(
            TargetStatusRecord(
                series=series,
                target=str(doc.get("application") or Path(source_name).stem),
                source=source_name,
                status=status,
                termination_reason=outcome.get("exit_reason") or okind,
                last_completed_stage=last_stage,
                stage_states=st_map,
                unresolved_imports=unres,
                unsupported_ops=unsup,
                unsupported_capabilities=list(doc.get("unsupported_capabilities", [])),
                failure_message=None if msg is None else str(msg),
            )
        )
        return records, comparisons, bisections

    if kind == "static_compatibility_report":
        unres = []
        missing_n = int(((doc.get("imports") or {}).get("ordinary") or {}).get("missing", 0))
        if missing_n:
            unres.append(f"<static:{missing_n} missing ordinary imports>")
        unsup = []
        first_unsup = (doc.get("instructions") or {}).get("first_unsupported_static")
        if isinstance(first_unsup, dict) and first_unsup.get("mnemonic"):
            unsup.append(str(first_unsup["mnemonic"]))
        records.append(
            TargetStatusRecord(
                series=series,
                target=Path(source_name).stem,
                source=source_name,
                status="static_only" if doc.get("status") == "accepted" else "failed",
                termination_reason=f"static:{doc.get('status')}",
                unresolved_imports=unres,
                unsupported_ops=unsup,
                failure_message=doc.get("reason"),
            )
        )
        return records, comparisons, bisections

    if "milestone" in doc and "status" in doc:
        st = str(doc.get("status"))
        norm_status = "pass" if st in {"pass", "measured"} else ("partial" if st == "blocked" else "failed")
        records.append(
            TargetStatusRecord(
                series=series,
                target=str(doc.get("fixture") or doc.get("metric") or doc.get("case") or source_name),
                source=source_name,
                status=norm_status,
                guest_instructions=doc.get("instructions"),
                termination_reason=doc.get("failure_class") or st,
                failure_message=doc.get("failure_detail") or doc.get("error"),
            )
        )
        return records, comparisons, bisections

    if "application" in doc and "exit_reason" in doc:
        exit_r = str(doc.get("exit_reason", ""))
        gs = doc.get("exit_status")
        is_ok = exit_r == "process-exit" and gs in (None, 0)
        st_map = {}
        for m in str(doc.get("milestones", "")).split(","):
            ms = m.strip()
            if ms:
                st_map[ms.replace("-", "_")] = "completed"
        records.append(
            TargetStatusRecord(
                series=series,
                target=str(doc["application"]),
                source=source_name,
                status="pass" if is_ok else "failed",
                guest_instructions=doc.get("instructions"),
                termination_reason=exit_r,
                last_completed_stage=list(st_map.keys())[-1] if st_map else None,
                stage_states=st_map,
            )
        )
        return records, comparisons, bisections

    records.append(
        TargetStatusRecord(
            series=series,
            target=Path(source_name).stem,
            source=source_name,
            status="malformed",
            failure_message="unrecognized JSON report schema",
            warnings=["unrecognized_json_schema"],
        )
    )
    return records, comparisons, bisections


def _parse_text_or_json(
    text: str, *, series: str, source_name: str
) -> tuple[list[TargetStatusRecord], list[dict[str, Any]], list[dict[str, Any]]]:
    stripped = text.strip()
    if not stripped:
        return (
            [
                TargetStatusRecord(
                    series=series,
                    target=Path(source_name).stem,
                    source=source_name,
                    status="malformed",
                    failure_message="empty report file",
                    warnings=["empty_file"],
                )
            ],
            [],
            [],
        )

    if stripped.startswith("{"):
        lines = [ln.strip() for ln in stripped.splitlines() if ln.strip()]
        if len(lines) > 1 and all(ln.startswith("{") for ln in lines):
            all_r: list[TargetStatusRecord] = []
            all_c: list[dict[str, Any]] = []
            all_b: list[dict[str, Any]] = []
            for idx, ln in enumerate(lines, 1):
                try:
                    r, c, b = _parse_single_json(json.loads(ln), series=series, source_name=f"{source_name}:{idx}")
                    all_r.extend(r)
                    all_c.extend(c)
                    all_b.extend(b)
                except json.JSONDecodeError as exc:
                    all_r.append(
                        TargetStatusRecord(
                            series=series,
                            target=Path(source_name).stem,
                            source=f"{source_name}:{idx}",
                            status="malformed",
                            failure_message=f"invalid JSONL line {idx}: {exc}",
                            warnings=["invalid_jsonl"],
                        )
                    )
            return all_r, all_c, all_b
        try:
            return _parse_single_json(json.loads(stripped), series=series, source_name=source_name)
        except json.JSONDecodeError as exc:
            return (
                [
                    TargetStatusRecord(
                        series=series,
                        target=Path(source_name).stem,
                        source=source_name,
                        status="malformed",
                        failure_message=f"malformed JSON: {exc}",
                        warnings=["malformed_json"],
                    )
                ],
                [],
                [],
            )

    # Trace / startup text log
    target = Path(source_name).stem
    steps: int | None = None
    term_reason: str | None = None
    st_map: dict[str, str] = {}
    last_stage: str | None = None
    unres: list[str] = []
    unsup_ops: list[str] = []
    unsup_caps: list[str] = []
    fail_msg: str | None = None
    outcome_kind: str | None = None
    guest_status: int | None = None
    warnings: list[str] = []

    for m in _STAGE_LINE_RE.finditer(text):
        st = m.group(1)
        if st == "entry":
            st_map["entry_started"] = "incomplete"
        elif st == "framebuffer":
            st_map["framebuffer_verified"] = "completed"
            last_stage = "framebuffer_verified"
        elif st != "exit":
            st_map[st] = "completed"
            last_stage = st

    exit_matches = list(_STEPS_RE.finditer(text))
    if exit_matches:
        last_ex = exit_matches[-1]
        steps = int(last_ex.group(1))
        raw_ex = last_ex.group(2).strip()
        m_rax = _TRAILING_RAX_RE.match(raw_ex)
        term_reason = m_rax.group(1).strip() if m_rax else raw_ex
        st_map["exit"] = "completed"

    for raw in text.splitlines():
        line = raw.strip()
        if line.startswith("trace program="):
            target = line.split(" ", 2)[1][8:]
        elif line.startswith("trace package ") and " entry=" in line:
            target = line.split(" entry=", 1)[1].split(" ", 1)[0]
        elif line.startswith("run failed:"):
            fail_msg = line[len("run failed:") :].strip()
            if steps is None:
                if ms := _STOPPED_RE.search(fail_msg):
                    steps = int(ms.group(1))
                    term_reason = term_reason or ms.group(2).strip()
        elif line.startswith("xenora-session-compat "):
            try:
                cdoc = json.loads(line[len("xenora-session-compat ") :].strip())
                if isinstance(cdoc, dict):
                    unsup_caps = list(cdoc.get("unsupported_capabilities", []))
            except json.JSONDecodeError as exc:
                warnings.append(f"truncated session-compat JSON: {exc}")
        elif line.startswith("xenora-startup "):
            try:
                sdoc = json.loads(line[len("xenora-startup ") :].strip())
                if isinstance(sdoc, dict):
                    s_map, s_last = _stage_map_from_startup(sdoc)
                    st_map.update(s_map)
                    if s_last is not None:
                        last_stage = s_last
                    out = sdoc.get("outcome")
                    if isinstance(out, dict):
                        outcome_kind = out.get("kind")
                        guest_status = out.get("guest_status")
                        if out.get("message") is not None:
                            fail_msg = str(out["message"])
            except json.JSONDecodeError as exc:
                warnings.append(f"truncated startup JSON: {exc}")

    combined_err = f"{fail_msg or ''} {term_reason or ''} {text}"
    for m in _UNRESOLVED_RE.finditer(combined_err):
        if m.group(1) not in unres:
            unres.append(m.group(1))
    for m in _ILLEGAL_RE.finditer(combined_err):
        op = (m.group(1) or m.group(2) or "").strip()
        if op and op not in unsup_ops:
            unsup_ops.append(op)

    if warnings and not st_map and steps is None and fail_msg is None:
        status = "malformed"
    elif outcome_kind == "verified" or (
        (outcome_kind == "guest_exit" or term_reason == "ProcessExit(0)")
        and guest_status in (None, 0)
        and fail_msg is None
    ):
        status = "pass"
    elif outcome_kind in {"wall_timeout", "unknown_worker_termination"}:
        status = "partial"
    elif fail_msg or term_reason or warnings:
        status = "failed"
    else:
        status = "malformed"
        warnings.append("no recognizable execution markers found")

    return (
        [
            TargetStatusRecord(
                series=series,
                target=target,
                source=source_name,
                status=status,
                guest_instructions=steps,
                termination_reason=term_reason or outcome_kind,
                last_completed_stage=last_stage,
                stage_states=st_map,
                unresolved_imports=unres,
                unsupported_ops=unsup_ops,
                unsupported_capabilities=unsup_caps,
                failure_message=fail_msg,
                warnings=warnings,
            )
        ],
        [],
        [],
    )


def _ingest_probe_dir(probe_dir: Path, series: str) -> TargetStatusRecord:
    unres: list[str] = []
    unsup_ops: list[str] = []
    warnings: list[str] = []
    static_doc: dict[str, Any] = {}
    rep_json = probe_dir / "candidate_static_report.json"
    if rep_json.is_file():
        try:
            static_doc = json.loads(rep_json.read_text(encoding="utf-8", errors="replace"))
        except json.JSONDecodeError as exc:
            warnings.append(f"invalid candidate_static_report.json: {exc}")

    miss_csv = probe_dir / "missing_imports.csv"
    if miss_csv.is_file():
        with miss_csv.open("r", encoding="utf-8", errors="replace", newline="") as fp:
            for row in csv.DictReader(fp):
                dep = f"{row.get('module', '?')}!{row.get('symbol_or_ordinal', '?')}"
                if dep not in unres:
                    unres.append(dep)

    cov_csv = probe_dir / "cpu_coverage.csv"
    if cov_csv.is_file():
        with cov_csv.open("r", encoding="utf-8", errors="replace", newline="") as fp:
            for row in csv.DictReader(fp):
                if row.get("dbt_supported") == "false" or row.get("interp_supported") == "false":
                    mnem = str(row.get("mnemonic", "?")).strip()
                    if mnem and mnem not in unsup_ops and len(unsup_ops) < 32:
                        unsup_ops.append(mnem)

    blocker_rva = static_doc.get("first_unsupported_dbt_rva")
    if blocker_rva and str(blocker_rva) != "none" and not unsup_ops:
        unsup_ops.append(f"RVA:{blocker_rva}")

    return TargetStatusRecord(
        series=series,
        target=probe_dir.name,
        source=f"{probe_dir.name}/probe",
        status="failed" if (unres or unsup_ops or warnings) else "static_only",
        termination_reason="probe_blocked" if (unres or unsup_ops) else "probe_ready",
        unresolved_imports=unres,
        unsupported_ops=unsup_ops,
        warnings=warnings,
    )


def ingest_series(series_specs: list[tuple[str, Path]]) -> dict[str, Any]:
    """Collect records, comparisons, bisections, and compute regression/recovery history."""
    records: list[TargetStatusRecord] = []
    comparisons: list[dict[str, Any]] = []
    bisections: list[dict[str, Any]] = []

    for series, path in series_specs:
        if not path.exists():
            records.append(
                TargetStatusRecord(
                    series=series,
                    target=path.name,
                    source=str(path),
                    status="malformed",
                    failure_message=f"missing input path: {path}",
                    warnings=["missing_path"],
                )
            )
            continue
        if path.is_dir():
            if (path / "candidate_static_report.json").is_file() or (path / "missing_imports.csv").is_file():
                records.append(_ingest_probe_dir(path, series))
            else:
                for child in sorted(path.rglob("*")):
                    if child.is_dir() and (
                        (child / "candidate_static_report.json").is_file()
                        or (child / "missing_imports.csv").is_file()
                    ):
                        records.append(_ingest_probe_dir(child, series))
                    elif child.is_file() and child.suffix in {".log", ".txt", ".json", ".jsonl"}:
                        if child.name == "candidate_static_report.json":
                            continue
                        r, c, b = _parse_text_or_json(
                            child.read_text(encoding="utf-8", errors="replace"),
                            series=series,
                            source_name=child.name,
                        )
                        records.extend(r)
                        comparisons.extend(c)
                        bisections.extend(b)
        else:
            r, c, b = _parse_text_or_json(
                path.read_text(encoding="utf-8", errors="replace"),
                series=series,
                source_name=path.name,
            )
            records.extend(r)
            comparisons.extend(c)
            bisections.extend(b)

    # Track per-target status transitions across ordered series
    history: list[dict[str, Any]] = []
    series_order = list(dict.fromkeys(s for s, _ in series_specs))
    by_target: dict[str, dict[str, TargetStatusRecord]] = {}
    for rec in records:
        by_target.setdefault(rec.target, {})[rec.series] = rec

    regressions = 0
    recoveries = 0
    for target_name, s_map in sorted(by_target.items()):
        ordered_pts = [s_map[s] for s in series_order if s in s_map]
        for idx in range(1, len(ordered_pts)):
            prev, curr = ordered_pts[idx - 1], ordered_pts[idx]
            if prev.status == "pass" and curr.status != "pass":
                transition = "regressed"
                regressions += 1
            elif prev.status != "pass" and curr.status == "pass":
                transition = "recovered"
                recoveries += 1
            elif prev.status == "pass" and curr.status == "pass":
                transition = "stable_pass"
            else:
                transition = "persistent_fail"
            history.append(
                {
                    "target": target_name,
                    "from_series": prev.series,
                    "to_series": curr.series,
                    "from_status": prev.status,
                    "to_status": curr.status,
                    "transition": transition,
                    "from_steps": prev.guest_instructions,
                    "to_steps": curr.guest_instructions,
                    "from_stage": prev.last_completed_stage,
                    "to_stage": curr.last_completed_stage,
                }
            )

    for cmp_doc in comparisons:
        if cmp_doc.get("regression_detected"):
            regressions += 1
            history.append(
                {
                    "target": str((cmp_doc.get("candidate") or {}).get("target") or "comparison"),
                    "from_series": str((cmp_doc.get("baseline") or {}).get("build_label") or "baseline"),
                    "to_series": str((cmp_doc.get("candidate") or {}).get("build_label") or "candidate"),
                    "from_status": str((cmp_doc.get("baseline") or {}).get("outcome_kind") or "?"),
                    "to_status": str((cmp_doc.get("candidate") or {}).get("outcome_kind") or "?"),
                    "transition": "regressed",
                    "from_steps": (cmp_doc.get("baseline") or {}).get("guest_instructions"),
                    "to_steps": (cmp_doc.get("candidate") or {}).get("guest_instructions"),
                    "from_stage": (cmp_doc.get("baseline") or {}).get("last_completed_stage"),
                    "to_stage": (cmp_doc.get("candidate") or {}).get("last_completed_stage"),
                }
            )

    unresolved_counts: dict[str, int] = {}
    unsup_op_counts: dict[str, int] = {}
    for rec in records:
        for dep in rec.unresolved_imports:
            unresolved_counts[dep] = unresolved_counts.get(dep, 0) + 1
        for op in rec.unsupported_ops:
            unsup_op_counts[op] = unsup_op_counts.get(op, 0) + 1

    stage_summary = {st: 0 for st in CANONICAL_STAGES}
    for rec in records:
        for st in CANONICAL_STAGES:
            if rec.stage_states.get(st) == "completed":
                stage_summary[st] += 1

    return {
        "schema_version": 1,
        "kind": "sentinel_dashboard_summary",
        "generated_at": datetime.now(timezone.utc).isoformat(),
        "overview": {
            "total_records": len(records),
            "passed": sum(1 for r in records if r.status == "pass"),
            "failed": sum(1 for r in records if r.status == "failed"),
            "partial": sum(1 for r in records if r.status == "partial"),
            "malformed": sum(1 for r in records if r.status == "malformed"),
            "static_only": sum(1 for r in records if r.status == "static_only"),
            "total_guest_instructions": sum(r.guest_instructions or 0 for r in records),
            "unique_unresolved_imports": len(unresolved_counts),
            "unique_unsupported_ops": len(unsup_op_counts),
            "regressions": regressions,
            "recoveries": recoveries,
        },
        "stage_completion_counts": stage_summary,
        "unresolved_imports": [
            {"symbol": k, "count": v}
            for k, v in sorted(unresolved_counts.items(), key=lambda kv: (-kv[1], kv[0]))
        ],
        "unsupported_operations": [
            {"operation": k, "count": v}
            for k, v in sorted(unsup_op_counts.items(), key=lambda kv: (-kv[1], kv[0]))
        ],
        "history": history,
        "bisections": bisections,
        "records": [r.to_dict() for r in records],
    }


def _svg_instruction_bars(records: list[dict[str, Any]]) -> str:
    items = [r for r in records if r.get("guest_instructions") is not None][:20]
    if not items:
        return '<p class="muted">No guest instruction counts recorded in supplied inputs.</p>'
    max_steps = max(max(int(r["guest_instructions"]), 1) for r in items)
    row_h = 26
    pad_l = 180
    chart_w = 460
    height = len(items) * row_h + 24
    bars = [f'<svg viewBox="0 0 740 {height}" width="100%" role="img" aria-label="Guest instruction counts">']
    for idx, rec in enumerate(items):
        y = 12 + idx * row_h
        steps = int(rec["guest_instructions"])
        w = max(2.0, (steps / max_steps) * chart_w)
        label = html.escape(f"{rec['series']}:{rec['target']}"[:24])
        color = "#2da44e" if rec["status"] == "pass" else ("#d29922" if rec["status"] == "partial" else "#f85149")
        bars.append(
            f'<text x="4" y="{y + 15}" fill="#c9d1d9" font-size="12" font-family="monospace">{label}</text>'
            f'<rect x="{pad_l}" y="{y + 3}" width="{w:.1f}" height="16" rx="3" fill="{color}" />'
            f'<text x="{pad_l + w + 8:.1f}" y="{y + 15}" fill="#8b949e" font-size="12" font-family="monospace">{steps:,}</text>'
        )
    bars.append("</svg>")
    return "".join(bars)


def render_html_dashboard(payload: dict[str, Any], *, title: str = "Xenora Sentinel Compatibility Dashboard") -> str:
    """Render a self-contained single-file HTML dashboard with zero external network dependencies."""
    ov = payload["overview"]
    safe_json = json.dumps(payload, sort_keys=True).replace("<", "\\u003c").replace("</", "<\\/")
    safe_title = html.escape(title)
    safe_generated = html.escape(str(payload["generated_at"]))
    inst_svg = _svg_instruction_bars(payload["records"])

    stage_headers = "".join(f"<th>{html.escape(st)}</th>" for st in CANONICAL_STAGES)
    stage_rows = []
    for rec in payload["records"]:
        cells = []
        for st in CANONICAL_STAGES:
            state = rec.get("stage_states", {}).get(st, "not_observed")
            badge_cls = {
                "completed": "st-ok",
                "incomplete": "st-warn",
                "unsupported": "st-unsup",
            }.get(state, "st-none")
            short_txt = {"completed": "OK", "incomplete": "INC", "unsupported": "UNSUP"}.get(state, "-")
            cells.append(f'<td class="cell {badge_cls}" title="{html.escape(state)}">{short_txt}</td>')
        steps_str = "n/a" if rec["guest_instructions"] is None else f"{rec['guest_instructions']:,}"
        stage_rows.append(
            f'<tr data-status="{html.escape(rec["status"])}" data-search="{html.escape((rec["series"] + " " + rec["target"] + " " + str(rec["termination_reason"] or "")).lower())}">'
            f"<td><code>{html.escape(rec['series'])}</code></td>"
            f"<td><strong>{html.escape(rec['target'])}</strong></td>"
            f'<td><span class="pill pill-{html.escape(rec["status"])}">{html.escape(rec["status"])}</span></td>'
            f"<td class=\"num\">{steps_str}</td>"
            f"<td><code>{html.escape(str(rec['termination_reason'] or 'n/a'))}</code></td>"
            + "".join(cells)
            + "</tr>"
        )

    unres_rows = "".join(
        f"<tr><td><code>{html.escape(u['symbol'])}</code></td><td class=\"num\">{u['count']}</td></tr>"
        for u in payload["unresolved_imports"]
    ) or '<tr><td colspan="2" class="muted">None observed</td></tr>'

    unsup_rows = "".join(
        f"<tr><td><code>{html.escape(u['operation'])}</code></td><td class=\"num\">{u['count']}</td></tr>"
        for u in payload["unsupported_operations"]
    ) or '<tr><td colspan="2" class="muted">None observed</td></tr>'

    hist_rows = "".join(
        f"<tr><td>{html.escape(h['target'])}</td>"
        f"<td><code>{html.escape(h['from_series'])} ({html.escape(h['from_status'])})</code> &rarr; "
        f"<code>{html.escape(h['to_series'])} ({html.escape(h['to_status'])})</code></td>"
        f'<td><span class="pill pill-{html.escape(h["transition"])}">{html.escape(h["transition"])}</span></td>'
        f"<td class=\"num\">{h['from_steps'] if h['from_steps'] is not None else 'n/a'} &rarr; {h['to_steps'] if h['to_steps'] is not None else 'n/a'}</td>"
        f"<td><code>{html.escape(str(h['from_stage'] or 'n/a'))}</code> &rarr; <code>{html.escape(str(h['to_stage'] or 'n/a'))}</code></td></tr>"
        for h in payload["history"]
    ) or '<tr><td colspan="5" class="muted">Supply 2+ series or comparisons to track regressions &amp; recoveries.</td></tr>'

    bisect_rows = "".join(
        f"<tr><td><code>{html.escape(str(b.get('first_bad_commit', ''))[:12])}</code></td>"
        f"<td>{html.escape(str(b.get('first_bad_subject', '')))}</td>"
        f"<td><code>{html.escape(str(b.get('good_commit', ''))[:10])}..{html.escape(str(b.get('bad_commit', ''))[:10])}</code></td>"
        f"<td class=\"num\">{b.get('evaluated_commits', 0)} (cache {b.get('cache_hits', 0)})</td></tr>"
        for b in payload["bisections"]
    ) or '<tr><td colspan="4" class="muted">No bisection reports attached.</td></tr>'

    return f"""<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>{safe_title}</title>
<style>
:root {{ --bg:#0d1117; --card:#161b22; --border:#30363d; --fg:#e6edf3; --muted:#8b949e; --ok:#2da44e; --bad:#f85149; --warn:#d29922; --accent:#58a6ff; }}
* {{ box-sizing:border-box; }}
body {{ margin:0; padding:24px; background:var(--bg); color:var(--fg); font:14px/1.5 -apple-system,BlinkMacSystemFont,"Segoe UI",sans-serif; }}
header {{ display:flex; flex-wrap:wrap; justify-content:space-between; align-items:baseline; border-bottom:1px solid var(--border); padding-bottom:12px; margin-bottom:20px; }}
h1 {{ margin:0; font-size:20px; }}
h2 {{ font-size:15px; margin:0 0 10px 0; color:var(--accent); }}
.muted {{ color:var(--muted); }}
.grid {{ display:grid; grid-template-columns:repeat(auto-fit,minmax(160px,1fr)); gap:12px; margin-bottom:20px; }}
.card {{ background:var(--card); border:1px solid var(--border); border-radius:8px; padding:14px; }}
.kpi {{ font-size:24px; font-weight:700; margin-top:4px; }}
.section {{ background:var(--card); border:1px solid var(--border); border-radius:8px; padding:16px; margin-bottom:18px; overflow-x:auto; }}
.split {{ display:grid; grid-template-columns:repeat(auto-fit,minmax(320px,1fr)); gap:16px; margin-bottom:18px; }}
.controls {{ display:flex; gap:10px; flex-wrap:wrap; margin-bottom:12px; }}
input, select {{ background:#010409; color:var(--fg); border:1px solid var(--border); border-radius:6px; padding:6px 10px; font-size:13px; }}
table {{ width:100%; border-collapse:collapse; font-size:12.5px; }}
th, td {{ border-bottom:1px solid var(--border); padding:7px 8px; text-align:left; white-space:nowrap; }}
th {{ color:var(--muted); font-weight:600; }}
td.num {{ text-align:right; font-variant-numeric:tabular-nums; font-family:ui-monospace,monospace; }}
.cell {{ text-align:center; font-family:ui-monospace,monospace; font-size:11px; }}
.st-ok {{ color:#3fb950; font-weight:700; }}
.st-warn {{ color:#d29922; font-weight:700; }}
.st-unsup {{ color:#8b949e; }}
.st-none {{ color:#484f58; }}
.pill {{ display:inline-block; padding:2px 8px; border-radius:12px; font-size:11px; font-weight:600; }}
.pill-pass, .pill-recovered, .pill-stable_pass {{ background:rgba(45,164,78,0.2); color:#3fb950; }}
.pill-failed, .pill-regressed {{ background:rgba(248,81,73,0.2); color:#f85149; }}
.pill-partial, .pill-malformed, .pill-persistent_fail {{ background:rgba(210,153,34,0.2); color:#d29922; }}
.pill-static_only {{ background:rgba(88,166,255,0.2); color:#58a6ff; }}
code {{ font-family:ui-monospace,SFMono-Regular,Menlo,monospace; font-size:12px; }}
</style>
</head>
<body>
<header>
  <h1>{safe_title}</h1>
  <span class="muted">Generated {safe_generated} &middot; Standalone Offline Report</span>
</header>

<div class="grid">
  <div class="card"><div class="muted">Targets / Runs</div><div class="kpi">{ov['total_records']}</div></div>
  <div class="card"><div class="muted">Clean Passes</div><div class="kpi" style="color:var(--ok)">{ov['passed']}</div></div>
  <div class="card"><div class="muted">Failed / Partial</div><div class="kpi" style="color:var(--bad)">{ov['failed'] + ov['partial']}</div></div>
  <div class="card"><div class="muted">Guest Instructions</div><div class="kpi">{ov['total_guest_instructions']:,}</div></div>
  <div class="card"><div class="muted">Unresolved Imports</div><div class="kpi" style="color:var(--warn)">{ov['unique_unresolved_imports']}</div></div>
  <div class="card"><div class="muted">Unsupported Ops</div><div class="kpi" style="color:var(--warn)">{ov['unique_unsupported_ops']}</div></div>
  <div class="card"><div class="muted">Regressions / Recoveries</div><div class="kpi">{ov['regressions']} / {ov['recoveries']}</div></div>
</div>

<div class="section">
  <h2>Guest Instruction Counts</h2>
  {inst_svg}
</div>

<div class="section">
  <h2>Startup Stage Progress &amp; Target Matrix</h2>
  <div class="controls">
    <input id="filter-text" type="search" placeholder="Filter series, target, or termination..." oninput="filterRows()">
    <select id="filter-status" onchange="filterRows()">
      <option value="all">All statuses</option>
      <option value="pass">pass</option>
      <option value="failed">failed</option>
      <option value="partial">partial</option>
      <option value="static_only">static_only</option>
      <option value="malformed">malformed</option>
    </select>
  </div>
  <table id="matrix-table">
    <thead>
      <tr><th>Series</th><th>Target</th><th>Status</th><th>Instructions</th><th>Termination</th>{stage_headers}</tr>
    </thead>
    <tbody>
      {''.join(stage_rows)}
    </tbody>
  </table>
</div>

<div class="split">
  <div class="section" style="margin-bottom:0">
    <h2>Unresolved Imports</h2>
    <table><thead><tr><th>Import Symbol</th><th>Occurrences</th></tr></thead><tbody>{unres_rows}</tbody></table>
  </div>
  <div class="section" style="margin-bottom:0">
    <h2>Unsupported Instructions / Operations</h2>
    <table><thead><tr><th>Instruction / Operation</th><th>Occurrences</th></tr></thead><tbody>{unsup_rows}</tbody></table>
  </div>
</div>

<div class="section" style="margin-top:18px">
  <h2>Regression &amp; Recovery History</h2>
  <table>
    <thead><tr><th>Target</th><th>Transition</th><th>Classification</th><th>Steps</th><th>Last Stage</th></tr></thead>
    <tbody>{hist_rows}</tbody>
  </table>
</div>

<div class="section">
  <h2>Automated Bisection Findings</h2>
  <table>
    <thead><tr><th>First Bad Commit</th><th>Subject</th><th>Range</th><th>Evaluated</th></tr></thead>
    <tbody>{bisect_rows}</tbody>
  </table>
</div>

<script id="sentinel-data" type="application/json">{safe_json}</script>
<script>
function filterRows() {{
  const q = (document.getElementById('filter-text').value || '').toLowerCase();
  const st = document.getElementById('filter-status').value;
  for (const tr of document.querySelectorAll('#matrix-table tbody tr')) {{
    const matchText = !q || (tr.dataset.search || '').includes(q);
    const matchSt = st === 'all' || tr.dataset.status === st;
    tr.style.display = (matchText && matchSt) ? '' : 'none';
  }}
}}
</script>
</body>
</html>
"""


def _parse_series_arg(raw: str) -> tuple[str, Path]:
    if "=" in raw:
        label, path_str = raw.split("=", 1)
        return label.strip() or "run", Path(path_str.strip())
    p = Path(raw)
    return p.stem or "run", p


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_b = sub.add_parser("build", help="generate standalone HTML dashboard from reports")
    p_b.add_argument(
        "--series",
        action="append",
        required=True,
        help="input report/dir, optionally formatted as LABEL=PATH (repeatable in chronological order)",
    )
    p_b.add_argument("--title", default="Xenora Sentinel Compatibility Dashboard")
    p_b.add_argument("--html-out", type=Path, required=True)
    p_b.add_argument("--json-out", type=Path, default=None)

    args = parser.parse_args(argv)
    if args.command == "build":
        specs = [_parse_series_arg(s) for s in args.series]
        payload = ingest_series(specs)
        html_doc = render_html_dashboard(payload, title=args.title)
        args.html_out.parent.mkdir(parents=True, exist_ok=True)
        args.html_out.write_text(html_doc, encoding="utf-8")
        if args.json_out:
            args.json_out.parent.mkdir(parents=True, exist_ok=True)
            args.json_out.write_text(
                json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8"
            )
        print(
            f"wrote dashboard: {args.html_out} "
            f"(records={payload['overview']['total_records']}, "
            f"regressions={payload['overview']['regressions']}, "
            f"recoveries={payload['overview']['recoveries']})"
        )
        return 0
    return 2


if __name__ == "__main__":
    sys.exit(main())
