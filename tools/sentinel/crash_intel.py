#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Operation SENTINEL Phase 3: Xenora crash and startup failure intelligence."""

from __future__ import annotations

import argparse
import csv
from dataclasses import asdict, dataclass, field
import json
from pathlib import Path
import re
import sys
from typing import Any

_UNRESOLVED_DEP_RE = re.compile(r"unresolved import dependency:\s*([^\s!]+!\S+)", re.I)
_MISSING_EXPORT_COUNT_RE = re.compile(r"(\d+)\s+required imports are unresolved\b", re.I)
_ILLEGAL_INSN_RE = re.compile(
    r"(?:IllegalInstruction\(([^)]+)\)|illegal or unsupported opcode:\s*(0x[0-9a-fA-F]+|\d+))",
    re.I,
)
_SYSCALL_RE = re.compile(r"(?:Syscall\(([^)]+)\)|guest executed SYSCALL \(([^)]+)\))", re.I)
_MEMORY_FAULT_TEXT_RE = re.compile(r"memory fault:\s*([^\n]+)", re.I)


def _extract_balanced_call(text: str, marker: str) -> str | None:
    """Extract balanced inner contents after `marker` (e.g. `MemoryFault(UnmappedAddress(4660))`)."""
    idx = text.find(marker)
    if idx == -1:
        return None
    start = idx + len(marker)
    depth = 1
    pos = start
    while pos < len(text) and depth > 0:
        ch = text[pos]
        if ch == "(":
            depth += 1
        elif ch == ")":
            depth -= 1
            if depth == 0:
                return text[start:pos].strip()
        pos += 1
    return text[start:].strip() or None
_RIP_RE = re.compile(r"\brip=(0x[0-9a-fA-F]+|[0-9a-fA-F]+)\b")
_PANIC_RE = re.compile(r"panicked at\s+(?:([^:\n]+:\d+)|'([^']+)')", re.I)
_SIGNAL_RE = re.compile(r"(?:\b(?:EXC_BAD_ACCESS|SIGSEGV|SIGABRT|SIGBUS)\b|worker_signal\s*[:=]\s*-?\d+)", re.I)
_HEX_RE = re.compile(r"0x[0-9a-fA-F]+")


@dataclass(frozen=True)
class FailureObservation:
    """Normalized failure extracted from one Xenora startup, crash, probe, or log artifact."""

    source: str
    target: str
    category: str
    signature: str
    message: str
    last_stage: str | None = None
    phase: str | None = None
    rip: str | None = None
    unresolved_imports: tuple[str, ...] = ()
    unsupported_instructions: tuple[str, ...] = ()
    memory_faults: tuple[str, ...] = ()

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass
class FailureCluster:
    """Grouped repeated failures sharing the same normalized signature."""

    signature: str
    category: str
    count: int = 0
    targets: list[str] = field(default_factory=list)
    last_stages: list[str] = field(default_factory=list)
    rips: list[str] = field(default_factory=list)
    unresolved_imports: list[str] = field(default_factory=list)
    unsupported_instructions: list[str] = field(default_factory=list)
    memory_faults: list[str] = field(default_factory=list)
    sample_messages: list[str] = field(default_factory=list)
    sources: list[str] = field(default_factory=list)

    def to_dict(self) -> dict[str, Any]:
        return {
            "signature": self.signature,
            "category": self.category,
            "count": self.count,
            "targets": self.targets,
            "last_stages": self.last_stages,
            "rips": self.rips,
            "unresolved_imports": self.unresolved_imports,
            "unsupported_instructions": self.unsupported_instructions,
            "memory_faults": self.memory_faults,
            "sample_messages": self.sample_messages,
            "sources": self.sources,
        }


def _dedup_append(dst: list[str], value: str | None, limit: int = 16) -> None:
    if value is not None and value != "" and value not in dst and len(dst) < limit:
        dst.append(value)


def _norm_hex(raw: str | None) -> str | None:
    if raw is None:
        return None
    s = raw.strip()
    if not s:
        return None
    try:
        return hex(int(s, 16) if s.lower().startswith("0x") else int(s, 10))
    except ValueError:
        return s


def _normalize_fault_variant(raw_inner: str) -> str:
    variant = raw_inner.strip()
    if "(" in variant:
        return variant.split("(", 1)[0].strip()
    return _HEX_RE.sub("0x<addr>", variant)[:64]


def _classify_message(
    msg: str,
    *,
    outcome_kind: str | None = None,
    phase: str | None = None,
    worker_signal: int | None = None,
    last_stage: str | None = None,
    rip: str | None = None,
    extra_unresolved: list[str] | None = None,
    extra_unsup_insn: list[str] | None = None,
) -> tuple[str, str, tuple[str, ...], tuple[str, ...], tuple[str, ...]]:
    unresolved = list(extra_unresolved or [])
    unsup_insns = list(extra_unsup_insn or [])
    mem_faults: list[str] = []

    for m in _UNRESOLVED_DEP_RE.finditer(msg):
        dep = m.group(1).strip()
        if dep not in unresolved:
            unresolved.append(dep)
    if unresolved:
        sig = f"unresolved_import:{unresolved[0]}" if len(unresolved) == 1 else f"unresolved_import:{unresolved[0]}+{len(unresolved)-1}"
        return "unresolved_import", sig, tuple(unresolved), tuple(unsup_insns), tuple(mem_faults)

    if _MISSING_EXPORT_COUNT_RE.search(msg):
        return "unresolved_import", "unresolved_import:package_missing_export", (), tuple(unsup_insns), ()

    if m_ill := _ILLEGAL_INSN_RE.search(msg):
        op = (m_ill.group(1) or m_ill.group(2) or "unknown").strip()
        if op not in unsup_insns:
            unsup_insns.append(op)
        return "unsupported_instruction", f"unsupported_instruction:{op}", tuple(unresolved), tuple(unsup_insns), ()

    if unsup_insns:
        return "unsupported_instruction", f"unsupported_instruction:{unsup_insns[0]}", tuple(unresolved), tuple(unsup_insns), ()

    if m_sys := _SYSCALL_RE.search(msg):
        nr = (m_sys.group(1) or m_sys.group(2) or "unknown").strip()
        unsup_insns.append(f"syscall:{nr}")
        return "unsupported_instruction", f"unsupported_syscall:{nr}", tuple(unresolved), tuple(unsup_insns), ()

    mem_inner = _extract_balanced_call(msg, "MemoryFault(")
    if mem_inner is None:
        if m_mem := _MEMORY_FAULT_TEXT_RE.search(msg):
            mem_inner = m_mem.group(1).strip()
    if mem_inner is not None:
        mem_faults.append(mem_inner)
        variant = _normalize_fault_variant(mem_inner)
        return "memory_fault", f"memory_fault:{variant}", tuple(unresolved), tuple(unsup_insns), tuple(mem_faults)

    for reason_tok, cat in (
        ("DivideError", "exception_or_trap"),
        ("GeneralProtection", "exception_or_trap"),
        ("SimdException", "exception_or_trap"),
        ("StackUnderflow", "exception_or_trap"),
        ("InvalidUnwind", "exception_or_trap"),
        ("ServiceAbiViolation", "service_abi_violation"),
        ("JitCacheExhausted", "jit_or_cache_failure"),
        ("PersistentCacheRejected", "jit_or_cache_failure"),
        ("StepLimitExceeded", "timeout"),
    ):
        if reason_tok.lower() in msg.lower():
            return cat, f"{cat}:{reason_tok}", tuple(unresolved), tuple(unsup_insns), ()

    if outcome_kind == "wall_timeout":
        return "timeout", f"wall_timeout:stage={last_stage or 'unknown'}", (), (), ()

    if worker_signal is not None:
        return "worker_crash", f"worker_signal:{worker_signal}", (), (), ()

    if m_panic := _PANIC_RE.search(msg):
        site = m_panic.group(1) or m_panic.group(2) or "panic"
        return "worker_crash", f"host_panic:{site}", (), (), ()

    if m_sig := _SIGNAL_RE.search(msg):
        return "worker_crash", f"crash:{m_sig.group(0)}", (), (), ()

    if outcome_kind in {"unknown_worker_termination", "supervisor_error"}:
        return "worker_crash", f"{outcome_kind}:stage={last_stage or 'unknown'}", (), (), ()

    if phase == "admission":
        norm_msg = _HEX_RE.sub("0x<hex>", msg.splitlines()[0].strip())[:72]
        return "admission_or_config", f"admission:{norm_msg}", (), (), ()

    norm = _HEX_RE.sub("0x<hex>", re.sub(r"\b\d+\b", "<n>", msg.splitlines()[0].strip()))[:72]
    return "other_failure", f"failure:{phase or 'unknown'}:{norm}", tuple(unresolved), tuple(unsup_insns), ()


def _parse_json_failure(source_name: str, doc: Any) -> list[FailureObservation]:
    if not isinstance(doc, dict):
        return [
            FailureObservation(
                source=source_name,
                target="unknown",
                category="malformed_or_incomplete",
                signature="malformed_report:non_object_json",
                message="JSON root is not an object",
            )
        ]

    # 1. Xenora startup report / session compat JSON
    if "outcome" in doc and ("events" in doc or doc.get("kind") == "session_compatibility_report"):
        outcome = doc.get("outcome")
        if not isinstance(outcome, dict):
            return [
                FailureObservation(
                    source=source_name,
                    target=str(doc.get("application") or "unknown"),
                    category="malformed_or_incomplete",
                    signature="malformed_report:missing_outcome",
                    message="startup/session report has missing outcome object",
                )
            ]
        kind = str(outcome.get("kind", "unknown"))
        if doc.get("protocol") in {"truncated", "malformed"} and kind in {"verified", "guest_exit"}:
            return [
                FailureObservation(
                    source=source_name,
                    target=str(doc.get("application") or "unknown"),
                    category="malformed_or_incomplete",
                    signature=f"malformed_report:protocol_{doc.get('protocol')}",
                    message=f"diagnostic protocol={doc.get('protocol')}",
                )
            ]
        if kind in {"verified"} or (kind == "guest_exit" and outcome.get("guest_status") in (None, 0)):
            return []
        target = str(doc.get("application") or Path(source_name).stem)
        last_stage = doc.get("last_completed_stage")
        if last_stage is None and isinstance(doc.get("stages"), list):
            completed = [
                str(s.get("detail") or s.get("category"))
                for s in doc["stages"]
                if isinstance(s, dict) and s.get("state") == "observed_completed"
            ]
            last_stage = completed[-1] if completed else None
        msg = str(outcome.get("message") or outcome.get("exit_reason") or kind)
        if kind == "guest_exit" and outcome.get("guest_status") not in (None, 0):
            msg = f"non-zero guest_status={outcome.get('guest_status')}: {msg}"
        sig_tuple = _classify_message(
            msg,
            outcome_kind=kind,
            phase=None if outcome.get("phase") is None else str(outcome.get("phase")),
            worker_signal=outcome.get("worker_signal"),
            last_stage=None if last_stage is None else str(last_stage),
        )
        return [
            FailureObservation(
                source=source_name,
                target=target,
                category=sig_tuple[0],
                signature=sig_tuple[1],
                message=msg,
                last_stage=None if last_stage is None else str(last_stage),
                phase=None if outcome.get("phase") is None else str(outcome.get("phase")),
                unresolved_imports=sig_tuple[2],
                unsupported_instructions=sig_tuple[3],
                memory_faults=sig_tuple[4],
            )
        ]

    # 2. XTRE StartupReport JSON (`application`, `exit_reason`, `milestones`)
    if "application" in doc and "exit_reason" in doc:
        exit_reason = str(doc.get("exit_reason", ""))
        exit_status = doc.get("exit_status")
        if exit_reason == "process-exit" and exit_status in (None, 0):
            return []
        msg = f"exit_reason={exit_reason} exit_status={exit_status} {doc.get('stderr', '')}".strip()
        milestones = [m.strip() for m in str(doc.get("milestones", "")).split(",") if m.strip()]
        last_stage = milestones[-1] if milestones else None
        sig_tuple = _classify_message(msg, last_stage=last_stage)
        return [
            FailureObservation(
                source=source_name,
                target=str(doc["application"]),
                category=sig_tuple[0],
                signature=sig_tuple[1],
                message=msg[:240],
                last_stage=last_stage,
                unresolved_imports=sig_tuple[2],
                unsupported_instructions=sig_tuple[3],
                memory_faults=sig_tuple[4],
            )
        ]

    # 3. `xenora inspect --format compat-json` (`static_compatibility_report`)
    if doc.get("kind") == "static_compatibility_report":
        findings: list[FailureObservation] = []
        target = Path(source_name).stem
        first_unsup = (doc.get("instructions") or {}).get("first_unsupported_static")
        if isinstance(first_unsup, dict) and first_unsup.get("mnemonic"):
            mnem = str(first_unsup["mnemonic"])
            rva = _norm_hex(first_unsup.get("rva"))
            findings.append(
                FailureObservation(
                    source=source_name,
                    target=target,
                    category="unsupported_instruction",
                    signature=f"unsupported_instruction:{mnem}",
                    message=f"first_unsupported_static at {rva}: {mnem}",
                    rip=rva,
                    unsupported_instructions=(mnem,),
                )
            )
        if doc.get("status") != "accepted" and doc.get("reason"):
            findings.append(
                FailureObservation(
                    source=source_name,
                    target=target,
                    category="admission_or_config",
                    signature=f"static_rejected:{str(doc['reason'])[:48]}",
                    message=str(doc["reason"]),
                )
            )
        missing_count = int(((doc.get("imports") or {}).get("ordinary") or {}).get("missing", 0))
        if missing_count > 0:
            findings.append(
                FailureObservation(
                    source=source_name,
                    target=target,
                    category="unresolved_import",
                    signature=f"static_import_gap:missing={missing_count}",
                    message=f"static compat report found {missing_count} missing ordinary imports",
                )
            )
        return findings

    # 4. Acceptance record (`milestone`, `status`, `failure_class`, `failure_detail`)
    if "milestone" in doc and "status" in doc:
        if doc.get("status") in {"pass", "measured", "blocked"}:
            return []
        msg = str(doc.get("failure_detail") or doc.get("error") or doc.get("status"))
        fc = None if doc.get("failure_class") is None else str(doc.get("failure_class"))
        target = str(doc.get("fixture") or doc.get("metric") or doc.get("case") or source_name)
        sig_tuple = _classify_message(msg, phase=fc)
        return [
            FailureObservation(
                source=source_name,
                target=target,
                category=sig_tuple[0],
                signature=sig_tuple[1],
                message=msg,
                phase=fc,
                unresolved_imports=sig_tuple[2],
                unsupported_instructions=sig_tuple[3],
                memory_faults=sig_tuple[4],
            )
        ]

    # 5. `xenora probe` candidate_static_report.json
    if "sha256" in doc and "unresolved_imports" in doc and "first_unsupported_dbt_rva" in doc:
        out: list[FailureObservation] = []
        target = Path(source_name).parent.name or Path(source_name).stem
        if int(doc.get("unresolved_imports", 0)) > 0:
            out.append(
                FailureObservation(
                    source=source_name,
                    target=target,
                    category="unresolved_import",
                    signature=f"probe_unresolved_imports:count={doc['unresolved_imports']}",
                    message=f"probe reported {doc['unresolved_imports']} unresolved imports",
                )
            )
        blocker_rva = doc.get("first_unsupported_dbt_rva")
        if blocker_rva and str(blocker_rva) != "none":
            out.append(
                FailureObservation(
                    source=source_name,
                    target=target,
                    category="unsupported_instruction",
                    signature=f"probe_dbt_blocker:{blocker_rva}",
                    message=f"First DBT blocker at RVA {blocker_rva}",
                    rip=_norm_hex(blocker_rva),
                )
            )
        return out

    return [
        FailureObservation(
            source=source_name,
            target=Path(source_name).stem,
            category="malformed_or_incomplete",
            signature="malformed_report:unrecognized_json_schema",
            message="JSON object did not match any known Xenora diagnostic schema",
        )
    ]


def parse_failures_from_text(text: str, *, source_name: str = "<input>") -> list[FailureObservation]:
    """Extract normalized FailureObservation entries from raw text logs or JSON/JSONL."""
    stripped = text.strip()
    if not stripped:
        return [
            FailureObservation(
                source=source_name,
                target=Path(source_name).stem,
                category="malformed_or_incomplete",
                signature="malformed_report:empty",
                message="empty report file",
            )
        ]

    if stripped.startswith("{"):
        lines = [ln.strip() for ln in stripped.splitlines() if ln.strip()]
        if len(lines) > 1 and all(ln.startswith("{") for ln in lines):
            obs: list[FailureObservation] = []
            for idx, ln in enumerate(lines, 1):
                try:
                    obs.extend(_parse_json_failure(f"{source_name}:{idx}", json.loads(ln)))
                except json.JSONDecodeError as exc:
                    obs.append(
                        FailureObservation(
                            source=f"{source_name}:{idx}",
                            target=Path(source_name).stem,
                            category="malformed_or_incomplete",
                            signature="malformed_report:invalid_jsonl",
                            message=f"line {idx}: invalid JSON ({exc})",
                        )
                    )
            return obs
        try:
            return _parse_json_failure(source_name, json.loads(stripped))
        except json.JSONDecodeError as exc:
            return [
                FailureObservation(
                    source=source_name,
                    target=Path(source_name).stem,
                    category="malformed_or_incomplete",
                    signature="malformed_report:invalid_json",
                    message=f"invalid JSON: {exc}",
                )
            ]

    # Multi-line CLI `--trace --startup-report` or crash stderr/stdout log
    target = Path(source_name).stem
    last_stage: str | None = None
    rips: list[str] = []
    run_failed_msgs: list[str] = []
    guest_fault_lines: list[str] = []
    malformed_markers: list[str] = []
    startup_obs: list[FailureObservation] = []
    saw_clean_startup = False
    exit_reason_msg: str | None = None

    for raw in text.splitlines():
        line = raw.strip()
        if not line:
            continue
        if line.startswith("xenora-session-compat "):
            try:
                compat_doc = json.loads(line[len("xenora-session-compat ") :].strip())
                if isinstance(compat_doc, dict) and not _parse_json_failure(source_name, compat_doc):
                    saw_clean_startup = True
            except json.JSONDecodeError as exc:
                malformed_markers.append(f"truncated xenora-session-compat JSON: {exc}")
            continue
        if line.startswith("trace program="):
            target = line.split(" ", 2)[1][8:]
        elif line.startswith("trace package ") and " entry=" in line:
            target = line.split(" entry=", 1)[1].split(" ", 1)[0]
        elif line.startswith("trace stage=exit "):
            if " exit=" in line:
                exit_part = line.split(" exit=", 1)[1].strip()
                if "ProcessExit(0)" not in exit_part and "Halt" != exit_part:
                    exit_reason_msg = exit_part
                elif exit_part == "Halt":
                    # Wait to see if run failed line clarifies Halt without exit
                    exit_reason_msg = exit_part
        elif line.startswith("trace stage="):
            st = line[12:].split(" ", 1)[0]
            if st != "entry":
                last_stage = st
        elif line.startswith("[guest-fault]"):
            guest_fault_lines.append(line)
            if m_rip := _RIP_RE.search(line):
                r = _norm_hex(m_rip.group(1))
                if r:
                    rips.append(r)
        elif line.startswith("run failed:"):
            run_failed_msgs.append(line[len("run failed:") :].strip())
        elif line.startswith("xenora-startup "):
            try:
                startup_doc = json.loads(line[len("xenora-startup ") :].strip())
                parsed_startup = _parse_json_failure(source_name, startup_doc)
                if parsed_startup:
                    startup_obs = parsed_startup
                else:
                    saw_clean_startup = True
                if isinstance(startup_doc, dict) and startup_doc.get("last_completed_stage"):
                    last_stage = str(startup_doc["last_completed_stage"])
            except json.JSONDecodeError as exc:
                malformed_markers.append(f"truncated xenora-startup JSON: {exc}")

    if saw_clean_startup and not startup_obs and not run_failed_msgs and not guest_fault_lines:
        return []

    # Combine collected failure evidence
    if startup_obs:
        enriched: list[FailureObservation] = []
        for item in startup_obs:
            merged_msg = item.message
            if guest_fault_lines and "[guest-fault]" not in merged_msg:
                merged_msg = f"{merged_msg} | {guest_fault_lines[-1]}"
            rip = item.rip or (rips[-1] if rips else None)
            sig_tuple = _classify_message(
                merged_msg,
                outcome_kind="wall_timeout" if item.category == "timeout" else None,
                phase=item.phase,
                last_stage=item.last_stage or last_stage,
                rip=rip,
            )
            enriched.append(
                FailureObservation(
                    source=item.source,
                    target=target if item.target in {"unknown", Path(source_name).stem} else item.target,
                    category=sig_tuple[0] if item.category == "other_failure" else item.category,
                    signature=sig_tuple[1] if item.signature.startswith("failure:") else item.signature,
                    message=merged_msg,
                    last_stage=item.last_stage or last_stage,
                    phase=item.phase,
                    rip=rip,
                    unresolved_imports=tuple(sorted(set(item.unresolved_imports) | set(sig_tuple[2]))),
                    unsupported_instructions=tuple(sorted(set(item.unsupported_instructions) | set(sig_tuple[3]))),
                    memory_faults=tuple(sorted(set(item.memory_faults) | set(sig_tuple[4]))),
                )
            )
        return enriched

    if malformed_markers and not run_failed_msgs and not guest_fault_lines:
        return [
            FailureObservation(
                source=source_name,
                target=target,
                category="malformed_or_incomplete",
                signature="malformed_report:truncated_startup_json",
                message="; ".join(malformed_markers),
                last_stage=last_stage,
                rip=rips[-1] if rips else None,
            )
        ]

    combined_msg = " | ".join(run_failed_msgs or guest_fault_lines)
    if combined_msg:
        rip = rips[-1] if rips else None
        sig_tuple = _classify_message(combined_msg, last_stage=last_stage, rip=rip)
        return [
            FailureObservation(
                source=source_name,
                target=target,
                category=sig_tuple[0],
                signature=sig_tuple[1],
                message=combined_msg,
                last_stage=last_stage,
                rip=rip,
                unresolved_imports=sig_tuple[2],
                unsupported_instructions=sig_tuple[3],
                memory_faults=sig_tuple[4],
            )
        ]

    if exit_reason_msg and exit_reason_msg != "Halt":
        sig_tuple = _classify_message(exit_reason_msg, last_stage=last_stage, rip=rips[-1] if rips else None)
        return [
            FailureObservation(
                source=source_name,
                target=target,
                category=sig_tuple[0],
                signature=sig_tuple[1],
                message=exit_reason_msg,
                last_stage=last_stage,
                rip=rips[-1] if rips else None,
                unresolved_imports=sig_tuple[2],
                unsupported_instructions=sig_tuple[3],
                memory_faults=sig_tuple[4],
            )
        ]

    # Check raw panic / crash signals anywhere in log
    for raw in text.splitlines():
        if _PANIC_RE.search(raw) or _SIGNAL_RE.search(raw) or _ILLEGAL_INSN_RE.search(raw) or ("MemoryFault(" in raw or _MEMORY_FAULT_TEXT_RE.search(raw)):
            sig_tuple = _classify_message(raw.strip(), last_stage=last_stage, rip=rips[-1] if rips else None)
            return [
                FailureObservation(
                    source=source_name,
                    target=target,
                    category=sig_tuple[0],
                    signature=sig_tuple[1],
                    message=raw.strip()[:240],
                    last_stage=last_stage,
                    rip=rips[-1] if rips else None,
                    unresolved_imports=sig_tuple[2],
                    unsupported_instructions=sig_tuple[3],
                    memory_faults=sig_tuple[4],
                )
            ]

    return []


def _parse_probe_dir(probe_dir: Path) -> list[FailureObservation]:
    out: list[FailureObservation] = []
    target = probe_dir.name
    miss_csv = probe_dir / "missing_imports.csv"
    if miss_csv.is_file():
        try:
            with miss_csv.open("r", encoding="utf-8", errors="replace", newline="") as fp:
                reader = csv.DictReader(fp)
                for row in reader:
                    mod = (row.get("module") or "unknown").strip()
                    sym = (row.get("symbol_or_ordinal") or "unknown").strip()
                    dep = f"{mod}!{sym}"
                    out.append(
                        FailureObservation(
                            source=str(miss_csv.name),
                            target=target,
                            category="unresolved_import",
                            signature=f"unresolved_import:{dep}",
                            message=f"missing import in probe: {dep} (iat_rva={row.get('iat_rva')})",
                            rip=_norm_hex(row.get("iat_rva")),
                            unresolved_imports=(dep,),
                        )
                    )
        except (OSError, csv.Error) as exc:
            out.append(
                FailureObservation(
                    source=str(miss_csv.name),
                    target=target,
                    category="malformed_or_incomplete",
                    signature="malformed_report:probe_missing_imports_csv",
                    message=str(exc),
                )
            )
    static_json = probe_dir / "candidate_static_report.json"
    if static_json.is_file() and not out:
        obs = parse_failures_from_text(
            static_json.read_text(encoding="utf-8", errors="replace"),
            source_name=f"{probe_dir.name}/candidate_static_report.json",
        )
        out.extend(obs)
    return out


def collect_failures(paths: list[Path]) -> list[FailureObservation]:
    """Load and parse failures across arbitrary files, probe dirs, or log directories."""
    observations: list[FailureObservation] = []
    for p in paths:
        if not p.exists():
            observations.append(
                FailureObservation(
                    source=str(p),
                    target=p.name,
                    category="malformed_or_incomplete",
                    signature="malformed_report:missing_path",
                    message=f"missing report path: {p}",
                )
            )
            continue
        if p.is_dir():
            if (p / "candidate_static_report.json").is_file() or (p / "missing_imports.csv").is_file():
                observations.extend(_parse_probe_dir(p))
            else:
                for child in sorted(p.rglob("*")):
                    if child.is_dir() and (
                        (child / "candidate_static_report.json").is_file()
                        or (child / "missing_imports.csv").is_file()
                    ):
                        observations.extend(_parse_probe_dir(child))
                    elif child.is_file() and child.suffix in {".log", ".txt", ".json", ".jsonl"}:
                        if child.name == "candidate_static_report.json":
                            continue
                        observations.extend(
                            parse_failures_from_text(
                                child.read_text(encoding="utf-8", errors="replace"),
                                source_name=child.name,
                            )
                        )
        else:
            observations.extend(
                parse_failures_from_text(
                    p.read_text(encoding="utf-8", errors="replace"),
                    source_name=p.name,
                )
            )
    return observations


def analyze_failures(observations: list[FailureObservation]) -> dict[str, Any]:
    """Group FailureObservation records by normalized signature and summarize diagnostics."""
    clusters: dict[str, FailureCluster] = {}
    by_category: dict[str, int] = {}
    all_unresolved: set[str] = set()
    all_unsupported_insns: set[str] = set()
    all_mem_faults: set[str] = set()

    for obs in observations:
        by_category[obs.category] = by_category.get(obs.category, 0) + 1
        cluster = clusters.get(obs.signature)
        if cluster is None:
            cluster = FailureCluster(signature=obs.signature, category=obs.category)
            clusters[obs.signature] = cluster
        cluster.count += 1
        _dedup_append(cluster.targets, obs.target)
        _dedup_append(cluster.last_stages, obs.last_stage)
        _dedup_append(cluster.rips, obs.rip)
        _dedup_append(cluster.sample_messages, obs.message, limit=5)
        _dedup_append(cluster.sources, obs.source)
        for u in obs.unresolved_imports:
            _dedup_append(cluster.unresolved_imports, u)
            all_unresolved.add(u)
        for insn in obs.unsupported_instructions:
            _dedup_append(cluster.unsupported_instructions, insn)
            all_unsupported_insns.add(insn)
        for mf in obs.memory_faults:
            _dedup_append(cluster.memory_faults, mf)
            all_mem_faults.add(mf)

    ordered = sorted(clusters.values(), key=lambda c: (-c.count, c.category, c.signature))
    return {
        "schema_version": 1,
        "kind": "sentinel_crash_intelligence",
        "total_failures": len(observations),
        "unique_signatures": len(ordered),
        "category_counts": dict(sorted(by_category.items())),
        "unresolved_imports_summary": sorted(all_unresolved),
        "unsupported_instructions_summary": sorted(all_unsupported_insns),
        "memory_faults_summary": sorted(all_mem_faults),
        "clusters": [c.to_dict() for c in ordered],
    }


def diff_crash_corpora(baseline: dict[str, Any], candidate: dict[str, Any]) -> dict[str, Any]:
    """Highlight newly introduced, resolved, and persistent failure signatures across builds."""
    base_map = {c["signature"]: c for c in baseline.get("clusters", [])}
    cand_map = {c["signature"]: c for c in candidate.get("clusters", [])}

    newly_introduced = [cand_map[s] for s in sorted(cand_map.keys() - base_map.keys())]
    newly_introduced.sort(key=lambda c: (-c["count"], c["category"], c["signature"]))

    resolved = [base_map[s] for s in sorted(base_map.keys() - cand_map.keys())]
    resolved.sort(key=lambda c: (-c["count"], c["category"], c["signature"]))

    persistent: list[dict[str, Any]] = []
    for sig in sorted(base_map.keys() & cand_map.keys()):
        b_cnt = int(base_map[sig]["count"])
        c_cnt = int(cand_map[sig]["count"])
        persistent.append(
            {
                "signature": sig,
                "category": cand_map[sig]["category"],
                "baseline_count": b_cnt,
                "candidate_count": c_cnt,
                "delta": c_cnt - b_cnt,
            }
        )
    persistent.sort(key=lambda p: (-p["delta"], -p["candidate_count"], p["signature"]))

    return {
        "schema_version": 1,
        "kind": "sentinel_crash_diff",
        "summary": {
            "baseline_total_failures": baseline.get("total_failures", 0),
            "candidate_total_failures": candidate.get("total_failures", 0),
            "newly_introduced_count": len(newly_introduced),
            "resolved_count": len(resolved),
            "persistent_count": len(persistent),
            "has_new_failures": bool(newly_introduced),
        },
        "newly_introduced": newly_introduced,
        "resolved": resolved,
        "persistent": persistent,
    }


def format_crash_markdown(summary: dict[str, Any]) -> str:
    """Render a grouped failure intelligence summary in Markdown."""
    lines = [
        "# Xenora Crash & Startup Failure Intelligence",
        "",
        f"- **Total observed failures:** `{summary['total_failures']}`",
        f"- **Unique signatures:** `{summary['unique_signatures']}`",
        f"- **Categories:** `{json.dumps(summary['category_counts'], sort_keys=True)}`",
        "",
        "## Grouped Failure Signatures",
        "",
        "| Count | Category | Signature | Targets | Last Stage / RIP | Sample Detail |",
        "| ---: | --- | --- | --- | --- | --- |",
    ]
    for cl in summary.get("clusters", []):
        stage_rip = ", ".join(filter(None, [*cl["last_stages"][:2], *cl["rips"][:2]])) or "n/a"
        sample = (cl["sample_messages"][0] if cl["sample_messages"] else "").replace("|", "\\|")[:100]
        lines.append(
            f"| {cl['count']} | `{cl['category']}` | `{cl['signature']}` | "
            f"{', '.join(cl['targets'][:3])} | `{stage_rip}` | {sample} |"
        )
    return "\n".join(lines) + "\n"


def format_crash_diff_markdown(diff: dict[str, Any]) -> str:
    """Render newly introduced vs resolved failure signatures across two builds."""
    s = diff["summary"]
    lines = [
        "# Xenora Failure Corpus Comparison",
        "",
        f"- **Baseline failures:** `{s['baseline_total_failures']}` -> **Candidate failures:** `{s['candidate_total_failures']}`",
        f"- **Newly introduced signatures:** `{s['newly_introduced_count']}`",
        f"- **Resolved signatures:** `{s['resolved_count']}`",
        "",
        "## Newly Introduced Failures",
        "",
    ]
    if not diff["newly_introduced"]:
        lines.append("- None.")
    else:
        for cl in diff["newly_introduced"]:
            lines.append(
                f"- **{cl['count']}x `{cl['signature']}`** ({cl['category']}) — targets: `{', '.join(cl['targets'])}`"
            )
    lines.extend(["", "## Resolved Failures", ""])
    if not diff["resolved"]:
        lines.append("- None.")
    else:
        for cl in diff["resolved"]:
            lines.append(f"- Previously {cl['count']}x `{cl['signature']}` ({cl['category']})")
    return "\n".join(lines) + "\n"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    sub = parser.add_subparsers(dest="command", required=True)

    p_an = sub.add_parser("analyze", help="parse and cluster failures across reports/logs")
    p_an.add_argument("inputs", nargs="+", type=Path)
    p_an.add_argument("--json-out", type=Path, default=None)
    p_an.add_argument("--md-out", type=Path, default=None)

    p_diff = sub.add_parser("diff", help="highlight newly introduced failures between two builds")
    p_diff.add_argument("--baseline", nargs="+", type=Path, required=True)
    p_diff.add_argument("--candidate", nargs="+", type=Path, required=True)
    p_diff.add_argument("--json-out", type=Path, default=None)
    p_diff.add_argument("--md-out", type=Path, default=None)
    p_diff.add_argument("--fail-on-new", action="store_true")

    args = parser.parse_args(argv)
    if args.command == "analyze":
        payload = analyze_failures(collect_failures(args.inputs))
        md = format_crash_markdown(payload)
        rc = 0
    else:
        base_summary = analyze_failures(collect_failures(args.baseline))
        cand_summary = analyze_failures(collect_failures(args.candidate))
        payload = diff_crash_corpora(base_summary, cand_summary)
        md = format_crash_diff_markdown(payload)
        rc = 1 if (args.fail_on_new and payload["summary"]["has_new_failures"]) else 0

    if args.json_out:
        args.json_out.parent.mkdir(parents=True, exist_ok=True)
        args.json_out.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")
    if args.md_out:
        args.md_out.parent.mkdir(parents=True, exist_ok=True)
        args.md_out.write_text(md, encoding="utf-8")
    if not args.json_out and not args.md_out:
        sys.stdout.write(md)
    return rc


if __name__ == "__main__":
    sys.exit(main())
