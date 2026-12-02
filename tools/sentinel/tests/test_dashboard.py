# SPDX-License-Identifier: GPL-3.0-or-later
"""Deterministic tests for Phase 4 standalone compatibility dashboard."""

from __future__ import annotations

import json
from pathlib import Path
import re
import sys
import tempfile
import unittest

TOOLS_SENTINEL = Path(__file__).resolve().parents[1]
if str(TOOLS_SENTINEL) not in sys.path:
    sys.path.insert(0, str(TOOLS_SENTINEL))

import dashboard


class DashboardTests(unittest.TestCase):
    def test_tracks_instructions_stages_unresolved_imports_history_and_zero_external_deps(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            s1 = root / "rev1"
            s2 = root / "rev2"
            s3 = root / "rev3"
            for d in (s1, s2, s3):
                d.mkdir()

            # Target A: passes rev1 (61 steps) -> regresses rev2 -> recovers rev3 (64 steps)
            (s1 / "app_a.log").write_text(
                "trace program=app_a.exe policy=any entry_step_limit=none wall_limit_ms=15000\n"
                "trace stage=parsed sections=2 entry_rva=0x1000\n"
                "trace stage=mapped base=0x150000000 entry_va=0x150001000\n"
                "trace stage=imports_bound bound_imports=4\n"
                "trace stage=exit entry_steps=61 exit=ProcessExit(0)\n"
                'xenora-startup {"schema_version":1,"events":[{"stage":"parsed","completed":true},{"stage":"mapped","completed":true},{"stage":"imports_bound","completed":true},{"stage":"entry_returned","completed":true}],"last_completed_stage":"entry_returned","protocol":"complete","outcome":{"kind":"guest_exit","guest_status":0,"worker_code":0}}\n',
                encoding="utf-8",
            )
            (s2 / "app_a.log").write_text(
                "trace program=app_a.exe policy=any entry_step_limit=none wall_limit_ms=15000\n"
                "trace stage=parsed sections=2 entry_rva=0x1000\n"
                "trace stage=exit entry_steps=12 exit=IllegalInstruction(0xf4)\n"
                "run failed: the program stopped without exiting after 12 entry steps: IllegalInstruction(0xf4)\n"
                'xenora-startup {"schema_version":1,"events":[{"stage":"parsed","completed":true}],"last_completed_stage":"parsed","protocol":"complete","outcome":{"kind":"known_failure","phase":"startup","message":"unresolved import dependency: foo.dll!Bar","worker_code":125}}\n',
                encoding="utf-8",
            )
            (s3 / "app_a.log").write_text(
                "trace program=app_a.exe policy=any entry_step_limit=none wall_limit_ms=15000\n"
                "trace stage=parsed sections=2 entry_rva=0x1000\n"
                "trace stage=mapped base=0x150000000 entry_va=0x150001000\n"
                "trace stage=imports_bound bound_imports=4\n"
                "trace stage=exit entry_steps=64 exit=ProcessExit(0)\n",
                encoding="utf-8",
            )

            # Probe dir with unresolved import & XSS canary string in symbol name
            probe_dir = s3 / "probe_game"
            probe_dir.mkdir()
            (probe_dir / "missing_imports.csv").write_text(
                'module,symbol_or_ordinal,iat_rva,import_kind\n"xgameruntime.dll","<script>X</script>",0x2100,name\n',
                encoding="utf-8",
            )

            # Malformed file handled gracefully
            (s3 / "corrupt.json").write_text("{not_json", encoding="utf-8")

            html_out = root / "dash.html"
            json_out = root / "dash.json"
            rc = dashboard.main(
                [
                    "build",
                    "--series",
                    f"r1={s1}",
                    "--series",
                    f"r2={s2}",
                    "--series",
                    f"r3={s3}",
                    "--html-out",
                    str(html_out),
                    "--json-out",
                    str(json_out),
                ]
            )
            self.assertEqual(rc, 0)
            summary = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertEqual(summary["overview"]["regressions"], 1)
            self.assertEqual(summary["overview"]["recoveries"], 1)
            self.assertEqual(summary["overview"]["malformed"], 1)
            self.assertEqual(summary["overview"]["total_guest_instructions"], 137)
            self.assertEqual(summary["stage_completion_counts"]["parsed"], 3)

            html_text = html_out.read_text(encoding="utf-8")
            # Zero external network URLs / CDN links
            self.assertFalse(re.search(r'(?:src|href)\s*=\s*["\']https?://', html_text, re.I))
            # XSS canary properly escaped
            self.assertNotIn("<script>X</script>", html_text)
            self.assertIn("&lt;script&gt;X&lt;/script&gt;", html_text)
            self.assertIn("IllegalInstruction", html_text)
            self.assertIn("foo.dll!Bar", html_text)
            self.assertEqual(
                [u["symbol"] for u in summary["unresolved_imports"]],
                ["foo.dll!Bar", "xgameruntime.dll!<script>X</script>"],
            )
            self.assertIn("recovered", html_text)
            self.assertIn("regressed", html_text)


if __name__ == "__main__":
    unittest.main()
