# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the offline per-DLL reprobe rollup through its CLI."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/audit/import_module_rollup.py"
FIXTURE = ROOT / "tests/audit/fixtures/module-rollup/reprobe.json"


def copy_fixture(test):
    temporary = tempfile.TemporaryDirectory()
    test.addCleanup(temporary.cleanup)
    target = Path(temporary.name) / "reprobe.json"
    shutil.copyfile(FIXTURE, target)
    return target


def run(report, *args):
    return subprocess.run(
        [sys.executable, str(SCRIPT), "--report", str(report), *args],
        cwd=ROOT,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
        timeout=10,
    )


class ImportModuleRollupTest(unittest.TestCase):
    def test_fixture_groups_case_insensitive_modules(self):
        report = json.loads(run(FIXTURE, "--format", "json").stdout)
        self.assertEqual(len(report["report_sha256"]), 64)
        self.assertEqual(report["module_count"], 3)
        modules = {row["library"]: row for row in report["modules"]}
        self.assertEqual(modules["kernel32.dll"]["missing_count"], 2)
        self.assertEqual(modules["kernel32.dll"]["partial_count"], 1)
        self.assertEqual(
            modules["api-ms-win-core-file-l1-1-0.dll"]["missing"],
            ["api-ms-win-core-file-l1-1-0.dll!GetFileTime (name)"],
        )
        self.assertEqual(modules["mfplat.dll"]["partial_count"], 1)
        self.assertEqual(report["scope"], "missing and partial labels enumerated by the reprobe report")

    def test_markdown_states_evidence_boundary(self):
        result = run(FIXTURE, "--format", "markdown")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("offline registry state", result.stdout)
        self.assertIn("| kernel32.dll | 2 | 1 |", result.stdout)
        self.assertIn("| mfplat.dll | 1 | 1 |", result.stdout)

    def test_cluster_label_count_drift_is_detected(self):
        report = copy_fixture(self)
        document = json.loads(report.read_text(encoding="utf-8"))
        document["clusters"][0]["missing"] = 3
        document["clusters"][0]["total"] = 4
        report.write_text(json.dumps(document), encoding="utf-8")
        result = run(report)
        self.assertEqual(result.returncode, 2)
        self.assertIn("2 labels, expected 3", result.stderr)

    def test_duplicate_label_is_detected(self):
        report = copy_fixture(self)
        document = json.loads(report.read_text(encoding="utf-8"))
        document["clusters"][1]["missing_imports"][0] = "kernel32.dll!Alpha (name)"
        report.write_text(json.dumps(document), encoding="utf-8")
        result = run(report)
        self.assertEqual(result.returncode, 2)
        self.assertIn("already listed as missing", result.stderr)

    def test_malformed_label_is_detected(self):
        report = copy_fixture(self)
        document = json.loads(report.read_text(encoding="utf-8"))
        document["clusters"][0]["missing_imports"][0] = "no-kind!Alpha"
        report.write_text(json.dumps(document), encoding="utf-8")
        result = run(report)
        self.assertEqual(result.returncode, 2)
        self.assertIn("expected a trailing (name) or (ordinal) kind", result.stderr)

    def test_status_count_drift_is_detected(self):
        report = copy_fixture(self)
        document = json.loads(report.read_text(encoding="utf-8"))
        document["status_counts"]["implemented"] = 1
        report.write_text(json.dumps(document), encoding="utf-8")
        result = run(report)
        self.assertEqual(result.returncode, 2)
        self.assertIn("status counts do not sum", result.stderr)


if __name__ == "__main__":
    unittest.main()
