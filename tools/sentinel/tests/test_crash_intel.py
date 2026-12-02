# SPDX-License-Identifier: GPL-3.0-or-later
"""Deterministic unit tests for Phase 3 crash intelligence & failure clustering."""

from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest

TOOLS_SENTINEL = Path(__file__).resolve().parents[1]
if str(TOOLS_SENTINEL) not in sys.path:
    sys.path.insert(0, str(TOOLS_SENTINEL))

import crash_intel


class CrashIntelTests(unittest.TestCase):
    def test_groups_repeated_failures_and_identifies_root_causes(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            b1 = root / "run1.log"
            b1.write_text(
                "trace program=app1.exe policy=any entry_step_limit=none wall_limit_ms=15000\n"
                "trace stage=parsed sections=3 entry_rva=0x1000\n"
                "run failed: unresolved import dependency: xgameruntime.dll!XGameRuntimeInitialize\n"
                'xenora-startup {"schema_version":1,"events":[{"stage":"parsed","completed":true}],"last_completed_stage":"parsed","protocol":"complete","outcome":{"kind":"known_failure","phase":"startup","message":"unresolved import dependency: xgameruntime.dll!XGameRuntimeInitialize","message_truncated":false,"worker_code":125}}\n',
                encoding="utf-8",
            )
            b2 = root / "run2.log"
            b2.write_text(
                "trace program=app2.exe policy=any entry_step_limit=none wall_limit_ms=15000\n"
                "run failed: unresolved import dependency: xgameruntime.dll!XGameRuntimeInitialize\n",
                encoding="utf-8",
            )
            b3 = root / "mem.log"
            b3.write_text(
                "trace program=mem.exe policy=any entry_step_limit=none wall_limit_ms=15000\n"
                "[guest-fault] phase=execute reason=MemoryFault(UnmappedAddress(4660)) rip=0x150001048\n"
                "run failed: the program stopped without exiting after 5 entry steps: MemoryFault(UnmappedAddress(4660))\n",
                encoding="utf-8",
            )
            b4 = root / "ill.log"
            b4.write_text(
                "trace program=cpu.exe policy=any entry_step_limit=none wall_limit_ms=15000\n"
                "[guest-fault] phase=decode reason=IllegalInstruction(0xf4) rip=0x150001080\n"
                "run failed: the program stopped without exiting after 12 entry steps: IllegalInstruction(0xf4)\n",
                encoding="utf-8",
            )
            clean_pass = root / "ok.log"
            clean_pass.write_text(
                "trace stage=exit entry_steps=61 exit=ProcessExit(0)\n"
                'xenora-session-compat {"schema_version":1,"kind":"session_compatibility_report","status":"completed","scope":"runtime_observed","source":"cli","protocol":"complete","application":null,"graphics_backend":null,"stages":[],"unsupported_capabilities":[],"outcome":{"kind":"guest_exit","guest_status":0,"worker_code":0,"worker_signal":null},"resources":{"open_handles":null},"interpretation":"ok"}\n'
                'xenora-startup {"schema_version":1,"events":[{"stage":"entry_returned","completed":true}],"last_completed_stage":"entry_returned","protocol":"complete","outcome":{"kind":"guest_exit","guest_status":0,"worker_code":0}}\n',
                encoding="utf-8",
            )

            summary = crash_intel.analyze_failures(crash_intel.collect_failures([root]))
            self.assertEqual(summary["total_failures"], 4)
            self.assertEqual(summary["unique_signatures"], 3)
            self.assertEqual(summary["clusters"][0]["signature"], "unresolved_import:xgameruntime.dll!XGameRuntimeInitialize")
            self.assertEqual(summary["clusters"][0]["count"], 2)
            self.assertIn("xgameruntime.dll!XGameRuntimeInitialize", summary["unresolved_imports_summary"])
            self.assertIn("0xf4", summary["unsupported_instructions_summary"])
            self.assertIn("UnmappedAddress(4660)", summary["memory_faults_summary"])

    def test_diff_highlights_newly_introduced_failures(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            base_dir = root / "base"
            cand_dir = root / "cand"
            base_dir.mkdir()
            cand_dir.mkdir()

            (base_dir / "old.log").write_text(
                "run failed: unresolved import dependency: foo.dll!Bar\n", encoding="utf-8"
            )
            (cand_dir / "old.log").write_text(
                "run failed: unresolved import dependency: foo.dll!Bar\n", encoding="utf-8"
            )
            (cand_dir / "new_fault.log").write_text(
                "run failed: the program stopped without exiting after 9 entry steps: IllegalInstruction(0x0f)\n",
                encoding="utf-8",
            )

            json_out = root / "diff.json"
            md_out = root / "diff.md"
            rc = crash_intel.main(
                [
                    "diff",
                    "--baseline",
                    str(base_dir),
                    "--candidate",
                    str(cand_dir),
                    "--json-out",
                    str(json_out),
                    "--md-out",
                    str(md_out),
                    "--fail-on-new",
                ]
            )
            self.assertEqual(rc, 1)
            diff = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertTrue(diff["summary"]["has_new_failures"])
            self.assertEqual(diff["summary"]["newly_introduced_count"], 1)
            self.assertEqual(diff["newly_introduced"][0]["signature"], "unsupported_instruction:0x0f")
            self.assertIn("Newly Introduced Failures", md_out.read_text(encoding="utf-8"))

    def test_probe_reports_and_malformed_inputs(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            probe_dir = root / "probe_game"
            probe_dir.mkdir()
            (probe_dir / "missing_imports.csv").write_text(
                'module,symbol_or_ordinal,iat_rva,import_kind\n"xgameruntime.dll","XGameRuntimeInitialize",0x00002100,name\n',
                encoding="utf-8",
            )
            bad_json = root / "corrupt.json"
            bad_json.write_text("{broken", encoding="utf-8")
            empty_log = root / "empty.log"
            empty_log.write_text("   \n", encoding="utf-8")
            trunc_startup = root / "trunc.log"
            trunc_startup.write_text(
                'trace program=t.exe policy=any entry_step_limit=none wall_limit_ms=15000\nxenora-startup {"schema_version":1\n',
                encoding="utf-8",
            )

            obs = crash_intel.collect_failures([probe_dir, bad_json, empty_log, trunc_startup, root / "missing.log"])
            summary = crash_intel.analyze_failures(obs)
            sigs = {c["signature"] for c in summary["clusters"]}
            self.assertIn("unresolved_import:xgameruntime.dll!XGameRuntimeInitialize", sigs)
            self.assertIn("malformed_report:invalid_json", sigs)
            self.assertIn("malformed_report:empty", sigs)
            self.assertIn("malformed_report:truncated_startup_json", sigs)
            self.assertIn("malformed_report:missing_path", sigs)


if __name__ == "__main__":
    unittest.main()
