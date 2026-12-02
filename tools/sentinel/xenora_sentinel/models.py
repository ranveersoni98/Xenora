# SPDX-License-Identifier: GPL-3.0-or-later
"""Data models for normalized Xenora execution reports and diffs."""

from __future__ import annotations

from dataclasses import asdict, dataclass, field
from typing import Any


@dataclass(frozen=True)
class StartupStageRecord:
    """Single observed or classified startup/session stage."""

    name: str
    completed: bool
    state: str = "observed_completed"
    detail: str | None = None

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> StartupStageRecord:
        return cls(
            name=str(data.get("name", "unknown")),
            completed=bool(data.get("completed", False)),
            state=str(data.get("state", "observed_completed" if data.get("completed") else "unknown")),
            detail=None if data.get("detail") is None else str(data.get("detail")),
        )


@dataclass(frozen=True)
class ServiceCallEvent:
    """Single observed runtime service invocation or import trace entry."""

    index: int
    module: str
    symbol: str
    status: str | None = None
    result: str | None = None
    rax: str | None = None
    line_number: int | None = None

    def signature_tuple(self) -> tuple[str, str, str | None, str | None, str | None]:
        return (self.module.lower(), self.symbol, self.status, self.result, self.rax)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, data: dict[str, Any], default_index: int = 0) -> ServiceCallEvent:
        return cls(
            index=int(data.get("index", default_index)),
            module=str(data.get("module", "unknown")),
            symbol=str(data.get("symbol", "unknown")),
            status=None if data.get("status") is None else str(data.get("status")),
            result=None if data.get("result") is None else str(data.get("result")),
            rax=None if data.get("rax") is None else str(data.get("rax")),
            line_number=None if data.get("line_number") is None else int(data.get("line_number")),
        )


@dataclass(frozen=True)
class FaultEvent:
    """Observed guest fault, decode failure, or SEH unwind diagnostic."""

    phase: str
    reason: str
    rip: str | None = None
    line_number: int | None = None
    raw: str = ""

    def signature_tuple(self) -> tuple[str, str, str | None]:
        return (self.phase, self.reason, self.rip)

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> FaultEvent:
        return cls(
            phase=str(data.get("phase", "unknown")),
            reason=str(data.get("reason", "unknown")),
            rip=None if data.get("rip") is None else str(data.get("rip")),
            line_number=None if data.get("line_number") is None else int(data.get("line_number")),
            raw=str(data.get("raw", "")),
        )


@dataclass
class NormalizedExecutionReport:
    """Normalized representation of a Xenora run or historical snapshot."""

    schema_version: int = 1
    source_kind: str = "unknown"
    build_label: str = "unknown"
    commit: str | None = None
    target: str | None = None
    guest_instructions: int | None = None
    termination_reason: str | None = None
    outcome_kind: str | None = None
    guest_status: int | None = None
    worker_code: int | None = None
    worker_signal: int | None = None
    failure_phase: str | None = None
    failure_message: str | None = None
    entry_va: str | None = None
    terminal_rip: str | None = None
    rip_sequence: list[list[str]] = field(default_factory=list)
    stages: list[StartupStageRecord] = field(default_factory=list)
    last_completed_stage: str | None = None
    bound_imports: int | None = None
    unresolved_imports: list[str] = field(default_factory=list)
    service_calls: list[ServiceCallEvent] = field(default_factory=list)
    faults: list[FaultEvent] = field(default_factory=list)
    parse_warnings: list[str] = field(default_factory=list)
    metadata: dict[str, Any] = field(default_factory=dict)

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema_version": self.schema_version,
            "kind": "sentinel_execution_snapshot",
            "source_kind": self.source_kind,
            "build_label": self.build_label,
            "commit": self.commit,
            "target": self.target,
            "guest_instructions": self.guest_instructions,
            "termination_reason": self.termination_reason,
            "outcome_kind": self.outcome_kind,
            "guest_status": self.guest_status,
            "worker_code": self.worker_code,
            "worker_signal": self.worker_signal,
            "failure_phase": self.failure_phase,
            "failure_message": self.failure_message,
            "entry_va": self.entry_va,
            "terminal_rip": self.terminal_rip,
            "rip_sequence": [list(pair) for pair in self.rip_sequence],
            "stages": [s.to_dict() for s in self.stages],
            "last_completed_stage": self.last_completed_stage,
            "bound_imports": self.bound_imports,
            "unresolved_imports": list(self.unresolved_imports),
            "service_calls": [c.to_dict() for c in self.service_calls],
            "faults": [f.to_dict() for f in self.faults],
            "parse_warnings": list(self.parse_warnings),
            "metadata": dict(self.metadata),
        }

    @classmethod
    def from_dict(cls, data: dict[str, Any]) -> NormalizedExecutionReport:
        return cls(
            schema_version=int(data.get("schema_version", 1)),
            source_kind=str(data.get("source_kind", "historical_snapshot")),
            build_label=str(data.get("build_label", "unknown")),
            commit=None if data.get("commit") is None else str(data.get("commit")),
            target=None if data.get("target") is None else str(data.get("target")),
            guest_instructions=_opt_int(data.get("guest_instructions")),
            termination_reason=_opt_str(data.get("termination_reason")),
            outcome_kind=_opt_str(data.get("outcome_kind")),
            guest_status=_opt_int(data.get("guest_status")),
            worker_code=_opt_int(data.get("worker_code")),
            worker_signal=_opt_int(data.get("worker_signal")),
            failure_phase=_opt_str(data.get("failure_phase")),
            failure_message=_opt_str(data.get("failure_message")),
            entry_va=_opt_str(data.get("entry_va")),
            terminal_rip=_opt_str(data.get("terminal_rip")),
            rip_sequence=[[str(p[0]), str(p[1])] for p in data.get("rip_sequence", []) if len(p) >= 2],
            stages=[StartupStageRecord.from_dict(s) for s in data.get("stages", []) if isinstance(s, dict)],
            last_completed_stage=_opt_str(data.get("last_completed_stage")),
            bound_imports=_opt_int(data.get("bound_imports")),
            unresolved_imports=[str(u) for u in data.get("unresolved_imports", [])],
            service_calls=[
                ServiceCallEvent.from_dict(c, idx)
                for idx, c in enumerate(data.get("service_calls", []))
                if isinstance(c, dict)
            ],
            faults=[FaultEvent.from_dict(f) for f in data.get("faults", []) if isinstance(f, dict)],
            parse_warnings=[str(w) for w in data.get("parse_warnings", [])],
            metadata=dict(data.get("metadata", {})) if isinstance(data.get("metadata"), dict) else {},
        )


@dataclass(frozen=True)
class DivergencePoint:
    """Single observed divergence between baseline and candidate execution reports."""

    dimension: str
    index: int | None
    description: str
    baseline_value: Any
    candidate_value: Any

    def to_dict(self) -> dict[str, Any]:
        return asdict(self)


@dataclass(frozen=True)
class ComparisonResult:
    """Complete execution comparison payload."""

    schema_version: int
    status: str
    regression_detected: bool
    baseline: dict[str, Any]
    candidate: dict[str, Any]
    earliest_divergence: DivergencePoint | None
    divergences: list[DivergencePoint]
    summary: dict[str, Any]

    def to_dict(self) -> dict[str, Any]:
        return {
            "schema_version": self.schema_version,
            "kind": "sentinel_execution_comparison",
            "status": self.status,
            "regression_detected": self.regression_detected,
            "baseline": self.baseline,
            "candidate": self.candidate,
            "earliest_divergence": (
                None if self.earliest_divergence is None else self.earliest_divergence.to_dict()
            ),
            "divergences": [d.to_dict() for d in self.divergences],
            "summary": self.summary,
        }


def _opt_int(value: Any) -> int | None:
    if value is None or isinstance(value, bool):
        return None
    try:
        return int(value)
    except (TypeError, ValueError):
        return None


def _opt_str(value: Any) -> str | None:
    return None if value is None else str(value)
