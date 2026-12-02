# SPDX-License-Identifier: GPL-3.0-or-later
"""Unit and integration tests for the Operation OVERDRIVE performance toolkit."""

from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest

TOOLS_PERF = Path(__file__).resolve().parents[1]
if str(TOOLS_PERF) not in sys.path:
    sys.path.insert(0, str(TOOLS_PERF))

from xenora_perf.dep_audit import parse_otool_libraries
from xenora_perf.metrics import (
    MetricRecord,
    _build_minimal_loop_pe,
    default_direction,
    parse_dbt_bench_json,
    run_measured,
    summarize_samples,
)
from xenora_perf.regress import IncompatibleReports, compare_reports
from xenora_perf.report import (
    render_comparison_markdown,
    render_report_markdown,
    write_json,
)


class ToolkitMetricsTests(unittest.TestCase):
    def test_summarize_samples_percentiles_and_mad(self) -> None:
        stats = summarize_samples([50.0, 10.0, 40.0, 20.0, 30.0])
        self.assertEqual(stats.count, 5)
        self.assertEqual(stats.min, 10.0)
        self.assertEqual(stats.q1, 20.0)
        self.assertEqual(stats.median, 30.0)
        self.assertEqual(stats.q3, 40.0)
        self.assertEqual(stats.iqr, 20.0)
        self.assertEqual(stats.mad, 10.0)
        self.assertAlmostEqual(stats.p95, 48.0)
        self.assertAlmostEqual(stats.p99, 49.6)
        self.assertEqual(stats.max, 50.0)

    def test_summarize_samples_rejects_empty_and_nonfinite(self) -> None:
        with self.assertRaises(ValueError):
            summarize_samples([])
        with self.assertRaises(ValueError):
            summarize_samples([1.0, float("nan")])
        with self.assertRaises(ValueError):
            summarize_samples([float("inf")])

    def test_direction_inference(self) -> None:
        self.assertEqual(default_direction("mips"), "higher")
        self.assertEqual(default_direction("ips"), "higher")
        self.assertEqual(default_direction("ms"), "lower")
        self.assertEqual(default_direction("kib"), "lower")

    def test_run_measured_collects_wait4_metrics(self) -> None:
        sample = run_measured([sys.executable, "-c", "print(sum(range(10000)))"])
        self.assertEqual(sample.returncode, 0)
        self.assertGreater(sample.wall_seconds, 0.0)
        self.assertGreater(sample.peak_rss_bytes, 0)
        self.assertGreaterEqual(sample.cpu_utilization_pct, 0.0)
        self.assertIn("49995000", sample.stdout)

    def test_minimal_loop_pe_has_valid_pe32plus_headers(self) -> None:
        pe, total = _build_minimal_loop_pe(100)
        self.assertEqual(total, 404)
        self.assertEqual(pe[:2], b"MZ")
        self.assertEqual(pe[0x80:0x84], b"PE\0\0")
        self.assertEqual(int.from_bytes(pe[0x84:0x86], "little"), 0x8664)
        self.assertEqual(int.from_bytes(pe[0x98:0x9A], "little"), 0x020B)

    def test_parse_dbt_bench_json_schema(self) -> None:
        sample_doc = {
            "workload": {"guest_instructions": 10002, "warmup_rounds": 10},
            "timings": {
                "interpreter": {
                    "samples": 101,
                    "median_ns": 185000,
                    "min_ns": 175000,
                    "max_ns": 200000,
                    "p95_ns": 195000,
                    "p99_ns": 198000,
                    "iqr_ns": 3000,
                    "median_mips": 54.06,
                },
                "cold_dbt": {
                    "samples": 101,
                    "median_ns": 520000,
                    "min_ns": 500000,
                    "max_ns": 600000,
                    "p95_ns": 570000,
                    "p99_ns": 585000,
                    "iqr_ns": 20000,
                    "median_mips": 19.23,
                },
                "warm_dbt": {
                    "samples": 101,
                    "median_ns": 91000,
                    "min_ns": 88000,
                    "max_ns": 110000,
                    "p95_ns": 105000,
                    "p99_ns": 108000,
                    "iqr_ns": 2000,
                    "median_mips": 109.91,
                },
            },
            "dispatch_details": {
                "profile": {
                    "cold": {
                        "translation_ns": 550000,
                        "decode_ns": 180000,
                        "codegen_ns": 160000,
                        "jit_publish_ns": 165000,
                        "native_dispatch_ns": 12000,
                    }
                }
            },
        }
        records = parse_dbt_bench_json("add-chain", "linked", sample_doc)
        by_name = {r.name: r for r in records}
        self.assertAlmostEqual(by_name["dbt/add-chain/linked/dbt_warm/mips"].stats.median, 109.91)
        self.assertAlmostEqual(by_name["dbt/add-chain/linked/profile_cold/decode"].stats.median, 180.0)


class RegressionTests(unittest.TestCase):
    def _report(self, *, commit: str, arch: str, hardware: str, lat: float, mips: float) -> dict:
        m_lat = MetricRecord.from_samples(
            name="cli/info/warm/latency",
            unit="ms",
            workload="info",
            samples=[lat, lat * 1.01, lat * 0.99],
        )
        m_mips = MetricRecord.from_samples(
            name="guest/loop/wall_mips",
            unit="mips",
            workload="loop",
            samples=[mips, mips * 1.01, mips * 0.99],
        )
        return {
            "schema_version": 1,
            "environment": {"commit": commit, "arch": arch, "hardware": hardware},
            "metrics": [m_lat.to_dict(), m_mips.to_dict()],
        }

    def test_regression_and_improvement_detection_both_directions(self) -> None:
        base = self._report(commit="aaa", arch="arm64", hardware="Apple M4", lat=10.0, mips=500.0)
        cand = self._report(commit="bbb", arch="arm64", hardware="Apple M4", lat=12.5, mips=650.0)
        comp = compare_reports(base, cand, threshold=1.10, noise_floor=0.03)
        self.assertTrue(comp["summary"]["has_regressions"])
        self.assertEqual(comp["summary"]["regressed"], 1)
        self.assertEqual(comp["summary"]["improved"], 1)
        by_name = {c["name"]: c for c in comp["comparisons"]}
        self.assertEqual(by_name["cli/info/warm/latency"]["status"], "regressed")
        self.assertEqual(by_name["guest/loop/wall_mips"]["status"], "improved")

    def test_noise_floor_suppresses_small_changes(self) -> None:
        base = self._report(commit="aaa", arch="arm64", hardware="Apple M4", lat=10.0, mips=500.0)
        cand = self._report(commit="bbb", arch="arm64", hardware="Apple M4", lat=10.2, mips=495.0)
        comp = compare_reports(base, cand, threshold=1.01, noise_floor=0.05)
        self.assertFalse(comp["summary"]["has_regressions"])
        self.assertEqual(comp["summary"]["unchanged"], 2)

    def test_incompatible_host_refused_unless_overridden(self) -> None:
        base = self._report(commit="aaa", arch="arm64", hardware="Apple M4", lat=10.0, mips=500.0)
        cand = self._report(commit="bbb", arch="arm64", hardware="Apple M5", lat=9.0, mips=550.0)
        with self.assertRaises(IncompatibleReports):
            compare_reports(base, cand)
        comp = compare_reports(base, cand, allow_host_mismatch=True)
        self.assertEqual(len(comp["host_mismatch_reasons"]), 1)


class ReportingAndDepAuditTests(unittest.TestCase):
    def test_otool_parser(self) -> None:
        sample = (
            "target/release/xenora:\n"
            "\t/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit (compatibility version 45.0.0)\n"
            "\t/usr/lib/libSystem.B.dylib (compatibility version 1.0.0)\n"
        )
        self.assertEqual(
            parse_otool_libraries(sample),
            [
                "/System/Library/Frameworks/AppKit.framework/Versions/C/AppKit",
                "/usr/lib/libSystem.B.dylib",
            ],
        )

    def test_json_and_markdown_roundtrip(self) -> None:
        m = MetricRecord.from_samples(
            name="guest/loop/wall_mips",
            unit="mips",
            workload="loop",
            samples=[500.0, 510.0, 520.0],
        )
        report = {
            "schema_version": 1,
            "environment": {"hardware": "Apple M4", "arch": "arm64", "commit": "abc"},
            "metrics": [m.to_dict()],
        }
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "nested" / "report.json"
            write_json(out, report)
            loaded = json.loads(out.read_text(encoding="utf-8"))
            self.assertEqual(loaded["metrics"][0]["name"], "guest/loop/wall_mips")
        md = render_report_markdown(report)
        self.assertIn("guest/loop/wall_mips", md)
        comp = compare_reports(report, report)
        comp_md = render_comparison_markdown(comp)
        self.assertIn("unchanged", comp_md)


if __name__ == "__main__":
    unittest.main()
