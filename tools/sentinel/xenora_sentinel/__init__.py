# SPDX-License-Identifier: GPL-3.0-or-later
"""Operation SENTINEL execution comparison and trace parsing modules."""

from .compare import compare_executions, load_execution_report, run_xenora_capture, save_snapshot
from .compare_report import format_comparison_json, format_comparison_markdown
from .models import (
    ComparisonResult,
    DivergencePoint,
    FaultEvent,
    NormalizedExecutionReport,
    ServiceCallEvent,
    StartupStageRecord,
)
from .parsers import parse_execution_report, parse_execution_text

__all__ = [
    "ComparisonResult",
    "DivergencePoint",
    "FaultEvent",
    "NormalizedExecutionReport",
    "ServiceCallEvent",
    "StartupStageRecord",
    "compare_executions",
    "format_comparison_json",
    "format_comparison_markdown",
    "load_execution_report",
    "parse_execution_report",
    "parse_execution_text",
    "run_xenora_capture",
    "save_snapshot",
]
