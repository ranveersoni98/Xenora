# SPDX-License-Identifier: GPL-3.0-or-later
"""Synthetic report checks only. No benchmark executable is launched."""

import json
from pathlib import Path
import runpy
import tempfile
import unittest

audit = runpy.run_path(str(Path(__file__).with_name("compare.py")))["audit"]
PHASES = ("interpreter", "cold_dbt", "warm_dbt")


class EvidenceTests(unittest.TestCase):
    def save(self, filename, data):
        (self.root / filename).write_text(json.dumps(data), encoding="utf-8")

    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        sides = ["baseline", "candidate"]
        self.meta = {
            "format_version": 1,
            "settings": dict(BUILD_LABEL="release", SAMPLES=101, WARMUP=10, LINKING="on", PROFILE=0),
            "variants": {s: dict(revision=s, tracked_changes=False) for s in sides},
            "order": [["frame-loop", 1, sides], ["frame-loop", 2, sides[::-1]]],
        }
        self.save("metadata.json", self.meta)
        self.save("paired-ratios.json", {"frame-loop": {
            p: dict(candidate_over_baseline=[0.5, 1.5], median=1) for p in PHASES
        }})
        for i, times in enumerate(((100, 50), (200, 300)), 1):
            stem = f"frame-loop-{i:02}"
            (self.root / f"{stem}-comparison.log").write_text(
                "Baseline: synthetic\nCandidate: synthetic\nSampling: single-mode -> single-mode\n"
                "Interpreter: synthetic\nCold DBT: synthetic\nWarm DBT: synthetic\n")
            for side, median in zip(sides, times):
                timing = dict(samples=101, min_ns=10, median_ns=median,
                              p95_ns=400, p99_ns=450, max_ns=500)
                self.filename = f"{stem}-{side}.json"
                self.report = dict(
                    format_version=1, benchmark="dbt_bench",
                    host=dict(cpu="test", os="macos", arch="aarch64"),
                    build=dict(debug_assertions=False, label="release"),
                    source=dict(revision=side, dirty=False),
                    workload=dict(name="frame-loop", warmup_rounds=10, guest_instructions=17469,
                                  instruction_budget=20000, guest_code_bytes=80),
                    cold_dbt_metrics=dict(instructions_executed=17469),
                    dispatch_details=dict(block_linking=True, native_branch_publication=False,
                                          paired_sampling=False, profile=None),
                    frame_loop=dict(frames=60, updates_per_frame=128),
                    timings=dict.fromkeys(PHASES, timing),
                )
                self.save(self.filename, self.report)

    def test_paired_not_pooled(self):
        result = audit(self.root)["frame-loop"]["warm_dbt"]
        self.assertEqual(result["median_ns"]["paired_change_percent"], 0)
        self.assertEqual(result["median_ns"]["candidate_round_median"], 175)
        self.assertEqual(result["p99_ns"]["candidate_over_baseline"], [1, 1])

    def test_invalid_evidence(self):
        for section, field, value in (
            ("cold_dbt_metrics", "instructions_executed", 17468),
            ("frame_loop", "frames", 59),
            ("host", "cpu", "changed"),
            ("dispatch_details", "block_linking", False),
            ("build", "debug_assertions", True),
            ("source", "revision", "baseline"),
            ("workload", "warmup_rounds", 0),
            ("warm_dbt", "samples", 100),
            ("warm_dbt", "median_ns", 299),
            ("warm_dbt", "p95_ns", 501),
            ("warm_dbt", "median_ns", True),
        ):
            with self.subTest(section=section, field=field, value=value):
                report = json.loads(json.dumps(self.report))
                target = report["timings"] if section in PHASES else report
                target[section][field] = value
                self.save(self.filename, report)
                with self.assertRaises(ValueError):
                    audit(self.root)

    def test_unbalanced_order(self):
        self.meta["order"][1][2].reverse()
        self.save("metadata.json", self.meta)
        with self.assertRaisesRegex(ValueError, "reordered"):
            audit(self.root)

    def test_missing_comparison(self):
        (self.root / "frame-loop-01-comparison.log").unlink()
        with self.assertRaises(FileNotFoundError):
            audit(self.root)

    def test_failed_comparison(self):
        (self.root / "frame-loop-01-comparison.log").write_text("dbt_bench: cannot compare")
        with self.assertRaisesRegex(ValueError, "incomplete comparison"):
            audit(self.root)
