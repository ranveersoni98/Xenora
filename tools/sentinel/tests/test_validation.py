# SPDX-License-Identifier: GPL-3.0-or-later
"""Validation tests for authored PE32+ fixtures, malformed reports, and integration."""

from __future__ import annotations

import json
from pathlib import Path
import struct
import sys
import tempfile
import unittest

TOOLS_SENTINEL = Path(__file__).resolve().parents[1]
if str(TOOLS_SENTINEL) not in sys.path:
    sys.path.insert(0, str(TOOLS_SENTINEL))

import sentinel
import validation


class ValidationCorpusTests(unittest.TestCase):
    def test_authored_pe_fixtures_have_valid_headers_and_expected_metadata(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            out_dir = Path(tmp) / "fixtures"
            specs = validation.generate_authored_fixture_suite(out_dir)
            self.assertEqual(len(specs), 5)

            by_name = {s.name: s for s in specs}
            self.assertEqual(by_name["halt-loop"].expected_steps, 30_003)
            self.assertEqual(by_name["divide-error"].expected_exit_substring, "DivideError")
            self.assertEqual(by_name["illegal-ud2"].expected_exit_substring, "IllegalInstruction")
            self.assertEqual(by_name["null-read"].expected_exit_substring, "MemoryFault")
            self.assertEqual(
                by_name["unresolved-import"].expected_exit_substring,
                "sentinel_missing.dll!SentinelMissingProc",
            )

            for spec in specs:
                data = Path(spec.path).read_bytes()
                self.assertEqual(data[:2], b"MZ")
                e_lfanew = struct.unpack_from("<I", data, 0x3C)[0]
                self.assertEqual(data[e_lfanew : e_lfanew + 4], b"PE\0\0")
                machine = struct.unpack_from("<H", data, e_lfanew + 4)[0]
                self.assertEqual(machine, 0x8664)
                opt_magic = struct.unpack_from("<H", data, e_lfanew + 24)[0]
                self.assertEqual(opt_magic, 0x020B)

            # Verify `.idata` section & import descriptor on unresolved-import PE
            imp_data = Path(by_name["unresolved-import"].path).read_bytes()
            self.assertIn(b"sentinel_missing.dll\x00", imp_data)
            self.assertIn(b"SentinelMissingProc\x00", imp_data)
            imp_rva, imp_size = struct.unpack_from("<II", imp_data, 0x98 + 120)
            self.assertEqual(imp_rva, 0x2000)
            self.assertEqual(imp_size, 40)

    def test_malformed_report_corpus_generation(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            corpus = validation.generate_malformed_report_corpus(Path(tmp) / "bad")
            self.assertEqual(len(corpus), 6)
            names = {p.name for p in corpus}
            self.assertIn("corrupt_json.json", names)
            self.assertIn("truncated_startup.log", names)
            self.assertIn("invalid_utf8.log", names)

    def test_sentinel_cli_help_and_selftest_dispatch(self) -> None:
        rc_help = sentinel.main(["--help"])
        self.assertEqual(rc_help, 0)
        rc_bad = sentinel.main(["no-such-cmd"])
        self.assertEqual(rc_bad, 2)

        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "authored"
            rc_gen = sentinel.main(["validate", "generate-authored", "--out-dir", str(out)])
            self.assertEqual(rc_gen, 0)
            self.assertTrue((out / "sentinel-halt-loop.exe").is_file())


if __name__ == "__main__":
    unittest.main()
