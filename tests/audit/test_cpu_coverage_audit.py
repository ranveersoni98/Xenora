# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the frozen CPU-coverage summary tool through its CLI."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/audit/cpu_coverage_audit.py"
FIXTURE = ROOT / "tests/audit/fixtures/cpu-coverage"


def run(*args):
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        cwd=ROOT,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
        timeout=10,
    )


def copy_fixture(test):
    temporary = tempfile.TemporaryDirectory()
    test.addCleanup(temporary.cleanup)
    target = Path(temporary.name) / "cpu-coverage"
    shutil.copytree(FIXTURE, target)
    return target / "cpu_coverage.csv", target / "candidate_static_report.json"


class CpuCoverageAuditTest(unittest.TestCase):
    def test_committed_fixture_validates(self):
        coverage, summary = copy_fixture(self)
        result = run("--coverage", str(coverage), "--summary", str(summary), "--format", "json")
        self.assertEqual(result.returncode, 0, result.stderr)
        report = json.loads(result.stdout)
        self.assertEqual(len(report["coverage_sha256"]), 64)
        self.assertTrue(report["summary_checked"])

    def test_json_derives_groups_and_first_blocker(self):
        coverage, summary = copy_fixture(self)
        report = json.loads(
            run("--coverage", str(coverage), "--summary", str(summary), "--format", "json").stdout
        )
        self.assertEqual(report["rows"], 4)
        self.assertEqual(report["dbt_supported"], 2)
        self.assertEqual(report["interp_supported"], 2)
        self.assertEqual(report["unsupported_rows"], 2)
        self.assertEqual(report["recognized_unsupported_slots"], 1)
        self.assertEqual(report["first_unsupported_dbt_rva"], "0x00002008")
        groups = {row["mnemonic"]: row for row in report["unsupported_groups"]}
        self.assertEqual(groups["0f_01"]["classification"], "recognized-two-byte-opcode")
        self.assertEqual(
            groups["int3"]["classification"], "explicit-breakpoint-mnemonic"
        )
        self.assertEqual(report["classifications"]["unclassified-single-byte-opcode"], 0)

    def test_markdown_states_evidence_boundary(self):
        coverage, _ = copy_fixture(self)
        result = run("--coverage", str(coverage), "--format", "markdown")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("static PE-byte observation", result.stdout)
        self.assertIn("| int3 | 1 |", result.stdout)
        self.assertIn("`0f 01`", result.stdout)

    def test_summary_count_drift_is_detected(self):
        coverage, summary = copy_fixture(self)
        document = json.loads(summary.read_text(encoding="utf-8"))
        document["recognized_unsupported_slots"] = 2
        summary.write_text(json.dumps(document), encoding="utf-8")
        result = run("--coverage", str(coverage), "--summary", str(summary))
        self.assertEqual(result.returncode, 2)
        self.assertIn("recognized_unsupported_slots is 2", result.stderr)

    def test_first_blocker_drift_is_detected(self):
        coverage, summary = copy_fixture(self)
        document = json.loads(summary.read_text(encoding="utf-8"))
        document["first_unsupported_dbt_rva"] = "0x00009000"
        summary.write_text(json.dumps(document), encoding="utf-8")
        result = run("--coverage", str(coverage), "--summary", str(summary))
        self.assertEqual(result.returncode, 2)
        self.assertIn("first_unsupported_dbt_rva is 0x00009000", result.stderr)

    def test_invalid_boolean_is_rejected(self):
        coverage, _ = copy_fixture(self)
        coverage.write_text(
            coverage.read_text(encoding="utf-8").replace(",true,true,", ",yes,true,"),
            encoding="utf-8",
        )
        result = run("--coverage", str(coverage))
        self.assertEqual(result.returncode, 2)
        self.assertIn("expected true or false", result.stderr)

    def test_traversal_order_defines_first_blocker(self):
        coverage, _ = copy_fixture(self)
        with coverage.open("a", encoding="utf-8") as output:
            output.write(
                '0x00001000,0x0000000140001000,"cd 80","opcode_0xcd",false,false,""\n'
            )
        report = json.loads(run("--coverage", str(coverage), "--format", "json").stdout)
        self.assertEqual(report["first_unsupported_dbt_rva"], "0x00002008")
        self.assertEqual(report["unsupported_rows"], 3)


if __name__ == "__main__":
    unittest.main()
