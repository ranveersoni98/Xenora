# SPDX-License-Identifier: GPL-3.0-or-later
"""JSON serialization and automated Markdown benchmark summary formatting."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any


def write_json(path: Path, payload: dict[str, Any]) -> None:
    """Write formatted JSON atomically via parent directory creation."""
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(json.dumps(payload, indent=2, sort_keys=True) + "\n", encoding="utf-8")


def render_report_markdown(report: dict[str, Any]) -> str:
    """Format a collected benchmark JSON report into an automated Markdown summary."""
    env = report.get("environment", {})
    lines = [
        "# Xenora Performance Summary (Operation OVERDRIVE)",
        "",
        "## Host Environment",
        "",
        "| Field | Value |",
        "| --- | --- |",
        f"| Hardware | {env.get('hardware', 'unknown')} ({env.get('arch', 'unknown')}) |",
        f"| Cores | {env.get('logical_cpus', '?')} total ({env.get('perf_cores', '?')}P + {env.get('eff_cores', '?')}E) |",
        f"| OS | macOS {env.get('os_version', 'unknown')} ({env.get('os_build', 'unknown')}) |",
        f"| Toolchain | {env.get('rustc', 'unknown')} / Python {env.get('python', 'unknown')} |",
        f"| Commit | `{env.get('commit', 'unknown')}` (dirty={env.get('dirty', 'unknown')}) |",
        f"| Power | {env.get('power_source', 'unknown')} |",
        f"| Thermal | {env.get('thermal', 'unknown')} |",
        "",
        "## Measured Metrics",
        "",
        "| Metric | Unit | n | Median | p95 | Min | Max | Workload |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: | --- |",
    ]
    for m in report.get("metrics", []):
        s = m["stats"]
        lines.append(
            f"| `{m['name']}` | {m['unit']} | {s['count']} | "
            f"{s['median']:.3f} | {s['p95']:.3f} | {s['min']:.3f} | {s['max']:.3f} | "
            f"{m.get('workload', '')} |"
        )
    return "\n".join(lines) + "\n"


def render_comparison_markdown(comparison: dict[str, Any]) -> str:
    """Format a before/after regression comparison report as Markdown."""
    s = comparison["summary"]
    lines = [
        "# Xenora Performance Comparison",
        "",
        f"- Baseline: `{comparison['baseline_commit']}`",
        f"- Candidate: `{comparison['candidate_commit']}`",
        f"- Threshold: `{comparison['threshold']:.2f}x`, Noise floor: `{comparison['noise_floor'] * 100:.1f}%`",
        f"- Summary: **{s['compared']}** compared, **{s['improved']}** improved, "
        f"**{s['unchanged']}** unchanged, **{s['regressed']}** regressed",
        "",
        "| Metric | Unit | Baseline | Candidate | Change % | Speedup | Status |",
        "| --- | --- | ---: | ---: | ---: | ---: | --- |",
    ]
    for row in comparison.get("comparisons", []):
        speedup = f"{row['speedup_factor']:.2f}x" if row.get("speedup_factor") is not None else "n/a"
        lines.append(
            f"| `{row['name']}` | {row['unit']} | {row['baseline_median']:.3f} | "
            f"{row['candidate_median']:.3f} | {row['pct_change']:+.2f}% | "
            f"{speedup} | **{row['status']}** |"
        )
    return "\n".join(lines) + "\n"


def render_dep_audit_markdown(audit: dict[str, Any]) -> str:
    """Format the Cargo and Mach-O dependency impact report as Markdown."""
    lines = [
        "# Xenora Dependency & Footprint Audit",
        "",
        f"Workspace crates: {audit['workspace_crates']} | Resolved packages: {audit['total_resolved_packages']}",
        "",
        "## Compiled Binary Footprint & Cold Probe",
        "",
        "| Binary | Arch | Size (KiB) | Linked Libs | Heavy Apple Frameworks | Probe Wall (ms) | Peak RSS (KiB) |",
        "| --- | --- | ---: | ---: | ---: | ---: | ---: |",
    ]
    for b in audit.get("binaries", []):
        lines.append(
            f"| `{b['name']}` | {','.join(b['archs'])} | {b['size_bytes'] / 1024:.1f} | "
            f"{b['linked_libraries_count']} | {len(b['heavy_apple_frameworks'])} | "
            f"{b['probe_wall_ms']:.3f} | {b['probe_peak_rss_kib']:.1f} |"
        )
    lines.extend(["", "## Identified Unnecessary Dependency Impacts", ""])
    for f in audit.get("findings", []):
        lines.append(f"### `{f['crate']}` -> `{f['dependency']}`")
        lines.append(f"- **Impact:** {f['impact']}")
        lines.append(f"- **Recommendation:** {f['recommendation']}")
        lines.append("")
    return "\n".join(lines)
