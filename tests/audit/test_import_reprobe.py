# SPDX-License-Identifier: GPL-3.0-or-later
"""Exercise the offline wanted-import reprobe through its public CLI."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/audit/import_reprobe.py"


def service(library, symbol, status):
    return {
        "library": library,
        "symbol": symbol,
        "kind": "name",
        "status": status,
        "status_explicit": True,
        "source": "manual",
        "data_import": False,
    }


def canonical(target):
    return {
        "library": target["library"],
        "symbol": target["symbol"],
        "kind": "name",
        "canonical_library": target["library"],
        "canonical_symbol": target["symbol"],
        "canonical_kind": "name",
        "canonical": True,
        "api_set": False,
    }


def api_set_alias(name, target):
    return {
        "library": "api-ms-win-core-sysinfo-l1-1-0.dll",
        "symbol": name,
        "kind": "name",
        "canonical_library": target["library"],
        "canonical_symbol": target["symbol"],
        "canonical_kind": "name",
        "canonical": False,
        "api_set": True,
    }


def snapshot(services):
    return {
        "schema": 1,
        "services": services,
        "keys": [canonical(row) for row in services],
        "typed": [],
    }


def inventory_report(document):
    """Build the published inventory shape from a raw registry snapshot."""
    services = [{**row, "family": "windows-system"} for row in document["services"]]
    by_key = {(row["library"].lower(), "name", row["symbol"]): row for row in document["services"]}
    aliases = []
    for row in document["keys"]:
        if row["canonical"]:
            continue
        target = by_key[
            (
                row["canonical_library"].lower(),
                row["canonical_kind"],
                row["canonical_symbol"],
            )
        ]
        aliases.append(
            {
                "library": row["library"],
                "symbol": row["symbol"],
                "kind": row["kind"],
                "canonical_library": row["canonical_library"],
                "canonical_symbol": row["canonical_symbol"],
                "canonical_kind": row["canonical_kind"],
                "api_set": row["api_set"],
                "status": target["status"],
            }
        )
    return {
        "aliases": aliases,
        "findings": [],
        "schema": 1,
        "services": services,
        "summary": {},
        "wanted": None,
    }


class ImportReprobeTest(unittest.TestCase):
    def setUp(self):
        self.temporary = tempfile.TemporaryDirectory()
        self.addCleanup(self.temporary.cleanup)
        directory = Path(self.temporary.name)
        self.snapshot = directory / "snapshot.json"
        self.wanted = directory / "wanted.csv"

        first = service("kernel32.dll", "Alpha", "implemented")
        second = service("kernel32.dll", "Beta", "partial")
        document = snapshot([first, second])
        document["keys"].append(api_set_alias("Beta", second))
        self.snapshot.write_text(json.dumps(document), encoding="utf-8")
        self.wanted.write_text(
            "module,symbol_or_ordinal,iat_rva,import_kind,startup_cluster\n"
            "KERNEL32.DLL,Alpha,0x1000,name,process and thread identity and handles\n"
            "api-ms-win-core-sysinfo-l1-1-0.dll,Beta,0x1008,name,clocks and system information\n"
            "kernel32.dll,Gamma,0x1010,name,file and package I/O\n",
            encoding="utf-8",
        )

    def run_tool(self, *extra, expected=0):
        result = subprocess.run(
            [
                sys.executable,
                str(SCRIPT),
                "--snapshot",
                str(self.snapshot),
                "--wanted",
                str(self.wanted),
                *extra,
            ],
            cwd=ROOT,
            text=True,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            check=False,
            timeout=10,
        )
        self.assertEqual(result.returncode, expected, (result.stdout, result.stderr))
        return result

    def test_json_groups_exact_bindings_by_cluster(self):
        report = json.loads(self.run_tool().stdout)
        self.assertEqual(report["distinct_imports"], 3)
        self.assertEqual(report["status_counts"]["missing"], 1)
        clusters = {row["cluster"]: row for row in report["clusters"]}
        self.assertEqual(clusters["process and thread identity and handles"]["implemented"], 1)
        self.assertEqual(clusters["clocks and system information"]["partial"], 1)
        self.assertEqual(
            clusters["file and package I/O"]["missing_imports"],
            ["kernel32.dll!Gamma (name)"],
        )
        self.assertEqual(len(report["snapshot_sha256"]), 64)
        self.assertEqual(len(report["wanted_sha256"]), 64)

    def test_markdown_lists_missing_names(self):
        output = self.run_tool("--format", "markdown").stdout
        self.assertIn("## Missing by cluster", output)
        self.assertIn("kernel32.dll!Gamma (name)", output)
        self.assertIn("offline registry state", output)

    def test_generated_inventory_report_is_accepted(self):
        first = service("kernel32.dll", "Alpha", "implemented")
        second = service("kernel32.dll", "Beta", "partial")
        document = snapshot([first, second])
        document["keys"].append(api_set_alias("Beta", second))
        self.snapshot.write_text(json.dumps(inventory_report(document)), encoding="utf-8")

        report = json.loads(self.run_tool().stdout)
        self.assertEqual(report["distinct_imports"], 3)
        self.assertEqual(report["status_counts"]["implemented"], 1)
        self.assertEqual(report["status_counts"]["partial"], 1)
        self.assertEqual(report["status_counts"]["missing"], 1)
        clusters = {row["cluster"]: row for row in report["clusters"]}
        self.assertEqual(
            clusters["clocks and system information"]["partial_imports"],
            ["api-ms-win-core-sysinfo-l1-1-0.dll!Beta (name)"],
        )
        self.assertEqual(
            clusters["file and package I/O"]["missing_imports"],
            ["kernel32.dll!Gamma (name)"],
        )
        self.assertEqual(len(report["snapshot_sha256"]), 64)

    def test_malformed_inventory_report_is_rejected(self):
        first = service("kernel32.dll", "Alpha", "implemented")
        report = inventory_report(snapshot([first]))
        del report["aliases"]
        self.snapshot.write_text(json.dumps(report), encoding="utf-8")
        result = self.run_tool(expected=2)
        self.assertIn("expected schema, services, aliases", result.stderr)

    def test_conflicting_cluster_metadata_is_rejected(self):
        self.wanted.write_text(
            "module,symbol_or_ordinal,iat_rva,import_kind,startup_cluster\n"
            "kernel32.dll,Alpha,0x1000,name,one\n"
            "KERNEL32.DLL,Alpha,0x1000,name,two\n",
            encoding="utf-8",
        )
        result = self.run_tool(expected=2)
        self.assertIn("conflicting clusters", result.stderr)

    def test_malformed_snapshot_is_rejected(self):
        self.snapshot.write_text('{"schema": 4}', encoding="utf-8")
        result = self.run_tool(expected=2)
        self.assertIn("expected schema", result.stderr)


if __name__ == "__main__":
    unittest.main()
