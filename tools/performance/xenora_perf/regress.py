# SPDX-License-Identifier: GPL-3.0-or-later
"""Performance regression detection and before/after comparisons."""

from __future__ import annotations

import math
from typing import Any


class IncompatibleReports(ValueError):
    """Raised when comparing reports from incompatible hosts or configurations."""


def _is_compatible(
    base_env: dict[str, Any],
    cand_env: dict[str, Any],
) -> tuple[bool, list[str]]:
    reasons: list[str] = []
    for key in ("arch", "hardware"):
        a = base_env.get(key)
        b = cand_env.get(key)
        if a and b and a != b:
            reasons.append(f"{key} differs ({a!r} vs {b!r})")
    return (not reasons), reasons


def _eval_metric(
    base: dict[str, Any],
    cand: dict[str, Any],
    *,
    threshold: float,
    noise_floor: float,
) -> dict[str, Any]:
    direction = base.get("direction", "lower")
    unit = base["unit"]
    b_med = float(base["stats"]["median"])
    c_med = float(cand["stats"]["median"])
    b_p95 = float(base["stats"]["p95"])
    c_p95 = float(cand["stats"]["p95"])

    if b_med <= 0.0:
        ratio = math.inf if c_med > 0.0 else 1.0
    else:
        ratio = c_med / b_med

    delta = c_med - b_med
    pct_change = ((c_med - b_med) / b_med * 100.0) if b_med > 0.0 else 0.0
    noise = abs(b_med) * noise_floor
    meaningful = abs(delta) > max(noise, math.ulp(max(abs(b_med), 1e-12)) * 8.0)

    if direction == "higher":
        # Lower throughput is a regression; ratio < 1/threshold means regressing.
        regressing = meaningful and (ratio < (1.0 / threshold))
        improved = meaningful and (ratio > threshold)
        speedup = ratio
    else:
        # Higher latency/memory is a regression; ratio > threshold means regressing.
        regressing = meaningful and (ratio > threshold)
        improved = meaningful and (ratio < (1.0 / threshold))
        speedup = (b_med / c_med) if c_med > 0.0 else math.inf

    status = "regressed" if regressing else ("improved" if improved else "unchanged")
    return {
        "name": base["name"],
        "unit": unit,
        "direction": direction,
        "workload": base.get("workload", ""),
        "baseline_median": b_med,
        "candidate_median": c_med,
        "baseline_p95": b_p95,
        "candidate_p95": c_p95,
        "delta": delta,
        "pct_change": round(pct_change, 3),
        "ratio": ratio,
        "speedup_factor": round(speedup, 4) if math.isfinite(speedup) else None,
        "meaningful": meaningful,
        "noise_floor": noise,
        "status": status,
    }


def compare_reports(
    baseline: dict[str, Any],
    candidate: dict[str, Any],
    *,
    threshold: float = 1.10,
    noise_floor: float = 0.03,
    allow_host_mismatch: bool = False,
) -> dict[str, Any]:
    """Compare baseline and candidate JSON reports and classify regressions."""
    if threshold <= 1.0:
        raise ValueError("regression threshold must be > 1.0 (e.g. 1.10 for 10%)")
    if noise_floor < 0.0:
        raise ValueError("noise_floor must be non-negative")

    base_env = baseline.get("environment", {})
    cand_env = candidate.get("environment", {})
    ok, reasons = _is_compatible(base_env, cand_env)
    if not ok and not allow_host_mismatch:
        raise IncompatibleReports("; ".join(reasons))

    base_map = {m["name"]: m for m in baseline.get("metrics", [])}
    cand_map = {m["name"]: m for m in candidate.get("metrics", [])}
    common = sorted(base_map.keys() & cand_map.keys())
    if not common:
        raise ValueError("no overlapping metrics between baseline and candidate reports")

    comparisons: list[dict[str, Any]] = []
    for name in common:
        b = base_map[name]
        c = cand_map[name]
        if b["unit"] != c["unit"]:
            raise IncompatibleReports(f"metric {name} unit mismatch ({b['unit']} vs {c['unit']})")
        comparisons.append(_eval_metric(b, c, threshold=threshold, noise_floor=noise_floor))

    regressed = [c["name"] for c in comparisons if c["status"] == "regressed"]
    improved = [c["name"] for c in comparisons if c["status"] == "improved"]
    unchanged = [c["name"] for c in comparisons if c["status"] == "unchanged"]
    return {
        "schema_version": 1,
        "baseline_commit": base_env.get("commit", "unknown"),
        "candidate_commit": cand_env.get("commit", "unknown"),
        "host_mismatch_reasons": reasons,
        "threshold": threshold,
        "noise_floor": noise_floor,
        "summary": {
            "compared": len(comparisons),
            "regressed": len(regressed),
            "improved": len(improved),
            "unchanged": len(unchanged),
            "baseline_only": sorted(base_map.keys() - cand_map.keys()),
            "candidate_only": sorted(cand_map.keys() - base_map.keys()),
            "has_regressions": bool(regressed),
        },
        "comparisons": comparisons,
    }
