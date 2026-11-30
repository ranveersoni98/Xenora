# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the static import-audit artifact validator through its CLI."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/audit/import_audit.py"
FIXTURE = ROOT / "tests/audit/fixtures/import-audit"


def run(*args):
    return subprocess.run(
        [sys.executable, str(SCRIPT), *args],
        cwd=ROOT,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        check=False,
    )


class ImportAuditTest(unittest.TestCase):
    def test_committed_fixture_validates(self):
        result = run("--audit-dir", str(FIXTURE))
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn("import audit: ok", result.stdout)

    def test_json_and_markdown_outputs_are_derived(self):
        result = run("--audit-dir", str(FIXTURE), "--json")
        self.assertEqual(result.returncode, 0, result.stderr)
        summary = json.loads(result.stdout)
        self.assertEqual(summary["import_slots"], 2)
        self.assertEqual(summary["unresolved"], 1)
        self.assertEqual(summary["first_blocker"], "0x00002000")

        markdown = run("--audit-dir", str(FIXTURE), "--markdown")
        self.assertEqual(markdown.returncode, 0, markdown.stderr)
        self.assertIn("clocks and system information", markdown.stdout)
        self.assertIn("artifact agreement only", markdown.stdout)

    def test_missing_import_row_is_detected(self):
        with tempfile.TemporaryDirectory() as temporary:
            target = Path(temporary) / "import-audit"
            shutil.copytree(FIXTURE, target)
            (target / "missing_imports.csv").write_text(
                "module,symbol_or_ordinal,iat_rva,import_kind\n", encoding="utf-8"
            )
            result = run("--audit-dir", str(target))
            self.assertEqual(result.returncode, 1)
            self.assertIn("no data rows", result.stderr)

    def test_summary_count_drift_is_detected(self):
        with tempfile.TemporaryDirectory() as temporary:
            target = Path(temporary) / "import-audit"
            shutil.copytree(FIXTURE, target)
            path = target / "runtime_gap_matrix.md"
            path.write_text(path.read_text(encoding="utf-8").replace("| 1 | 0 |", "| 2 | 0 |"), encoding="utf-8")
            result = run("--audit-dir", str(target))
            self.assertEqual(result.returncode, 1)
            self.assertIn("wrong slot count", result.stderr)

    def test_first_blocker_drift_is_detected(self):
        with tempfile.TemporaryDirectory() as temporary:
            target = Path(temporary) / "import-audit"
            shutil.copytree(FIXTURE, target)
            path = target / "candidate_static_report.json"
            report = json.loads(path.read_text(encoding="utf-8"))
            report["first_unsupported_dbt_rva"] = "0x00009000"
            path.write_text(json.dumps(report), encoding="utf-8")
            result = run("--audit-dir", str(target))
            self.assertEqual(result.returncode, 1)
            self.assertIn("first unsupported RVA", result.stderr)


if __name__ == "__main__":
    unittest.main()
