# SPDX-License-Identifier: GPL-3.0-or-later
"""JSON and Markdown formatters for Sentinel execution comparisons."""

from __future__ import annotations

import json
from typing import Any

from .models import ComparisonResult


def format_comparison_json(result: ComparisonResult) -> str:
    """Serialize a ComparisonResult into machine-readable indented JSON."""
    return json.dumps(result.to_dict(), indent=2, sort_keys=True)


def _fmt_val(value: Any) -> str:
    if value is None:
        return "n/a"
    if isinstance(value, (list, dict)):
        return json.dumps(value, sort_keys=True)
    return str(value)


def format_comparison_markdown(result: ComparisonResult) -> str:
    """Render a concise human-readable Markdown summary for PRs and logs."""
    lines = [
        "# Xenora Execution Comparison Report",
        "",
        f"- **Status:** `{result.status}`",
        f"- **Regression detected:** `{result.regression_detected}`",
        f"- **Baseline:** `{result.baseline.get('build_label')}` (commit `{result.baseline.get('commit') or 'unknown'}`, target `{result.baseline.get('target') or 'unknown'}`)",
        f"- **Candidate:** `{result.candidate.get('build_label')}` (commit `{result.candidate.get('commit') or 'unknown'}`, target `{result.candidate.get('target') or 'unknown'}`)",
        "",
    ]

    if result.earliest_divergence is not None:
        d = result.earliest_divergence
        lines.extend(
            [
                "## Earliest Observable Divergence",
                "",
                f"- **Dimension:** `{d.dimension}`" + (f" (index `{d.index}`)" if d.index is not None else ""),
                f"- **Detail:** {d.description}",
                "",
            ]
        )
    else:
        lines.extend(["## Earliest Observable Divergence", "", "- None (`identical`).", ""])

    lines.extend(
        [
            "## Side-by-Side Execution Metrics",
            "",
            "| Field | Baseline | Candidate |",
            "| --- | --- | --- |",
            f"| Guest instructions | `{_fmt_val(result.baseline.get('guest_instructions'))}` | `{_fmt_val(result.candidate.get('guest_instructions'))}` |",
            f"| Outcome kind | `{_fmt_val(result.baseline.get('outcome_kind'))}` | `{_fmt_val(result.candidate.get('outcome_kind'))}` |",
            f"| Termination reason | `{_fmt_val(result.baseline.get('termination_reason'))}` | `{_fmt_val(result.candidate.get('termination_reason'))}` |",
            f"| Guest exit status | `{_fmt_val(result.baseline.get('guest_status'))}` | `{_fmt_val(result.candidate.get('guest_status'))}` |",
            f"| Entry VA | `{_fmt_val(result.baseline.get('entry_va'))}` | `{_fmt_val(result.candidate.get('entry_va'))}` |",
            f"| Terminal RIP | `{_fmt_val(result.baseline.get('terminal_rip'))}` | `{_fmt_val(result.candidate.get('terminal_rip'))}` |",
            f"| Last completed stage | `{_fmt_val(result.baseline.get('last_completed_stage'))}` | `{_fmt_val(result.candidate.get('last_completed_stage'))}` |",
            f"| Runtime service calls | `{_fmt_val(result.baseline.get('service_call_count'))}` | `{_fmt_val(result.candidate.get('service_call_count'))}` |",
            f"| Unresolved imports | `{_fmt_val(result.baseline.get('unresolved_imports'))}` | `{_fmt_val(result.candidate.get('unresolved_imports'))}` |",
            "",
            "## All Detected Divergences",
            "",
        ]
    )

    if not result.divergences:
        lines.append("- None.")
    else:
        for idx, div in enumerate(result.divergences, 1):
            lines.append(f"{idx}. **`{div.dimension}`** — {div.description}")

    return "\n".join(lines) + "\n"
