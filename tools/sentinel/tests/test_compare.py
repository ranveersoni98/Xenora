# SPDX-License-Identifier: GPL-3.0-or-later
"""Deterministic unit tests for Phase 1 execution comparison and trace parsing."""

from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest

TOOLS_SENTINEL = Path(__file__).resolve().parents[1]
if str(TOOLS_SENTINEL) not in sys.path:
    sys.path.insert(0, str(TOOLS_SENTINEL))

import compare_cli
from xenora_sentinel import (
    compare_executions,
    format_comparison_json,
    format_comparison_markdown,
    load_execution_report,
    parse_execution_report,
    save_snapshot,
)


GOOD_TRACE = """\
trace program=app.exe policy=any entry_step_limit=none wall_limit_ms=15000
trace stage=parsed sections=2 entry_rva=0x1000
trace stage=mapped base=0x150000000 entry_va=0x150001000
trace stage=relocated dir64_applied=0
trace stage=imports_bound bound_imports=3
trace stage=tls_completed tls_callbacks=0 native_steps=0
trace stage=entry step_limit=100000
[service-enter] module=ucrtbase.dll symbol="memset" status=Partial
[service-leave] result=Ok(()) rax=0x20000ffb0
[service-enter] module=ucrtbase.dll symbol="memcpy" status=Partial
[service-leave] result=Ok(()) rax=0x20000ffb0
[service-enter] module=kernel32.dll symbol="ExitProcess" status=Partial
[service-leave] result=Err(ProcessExit(0)) rax=0x0
trace stage=exit entry_steps=61 exit=ProcessExit(0)
xenora-startup {"schema_version":1,"events":[{"stage":"parsed","completed":true},{"stage":"mapped","completed":true},{"stage":"relocated","completed":true},{"stage":"imports_bound","completed":true},{"stage":"tls_completed","completed":true},{"stage":"entry_started","completed":false},{"stage":"entry_returned","completed":true}],"last_completed_stage":"entry_returned","protocol":"complete","outcome":{"kind":"guest_exit","guest_status":0,"worker_code":0}}
"""


SERVICE_DIVERGENCE_TRACE = """\
trace program=app.exe policy=any entry_step_limit=none wall_limit_ms=15000
trace stage=parsed sections=2 entry_rva=0x1000
trace stage=mapped base=0x150000000 entry_va=0x150001000
trace stage=relocated dir64_applied=0
trace stage=imports_bound bound_imports=3
trace stage=tls_completed tls_callbacks=0 native_steps=0
trace stage=entry step_limit=100000
[service-enter] module=ucrtbase.dll symbol="memset" status=Partial
[service-leave] result=Ok(()) rax=0x20000ffb0
[service-enter] module=ucrtbase.dll symbol="memcpy" status=Partial
[service-leave] result=Err(MemoryFault(UnmappedAddress(4660))) rax=0x0
[guest-fault] phase=execute reason=MemoryFault(UnmappedAddress(4660)) rip=0x150001048
trace stage=exit entry_steps=22 exit=MemoryFault(UnmappedAddress(4660))
run failed: the program stopped without exiting after 22 entry steps: MemoryFault(UnmappedAddress(4660))
xenora-startup {"schema_version":1,"events":[{"stage":"parsed","completed":true},{"stage":"mapped","completed":true},{"stage":"relocated","completed":true},{"stage":"imports_bound","completed":true},{"stage":"tls_completed","completed":true},{"stage":"entry_started","completed":false},{"stage":"entry_returned","completed":true}],"last_completed_stage":"entry_returned","protocol":"complete","outcome":{"kind":"known_failure","phase":"execution","message":"the program stopped without exiting after 22 entry steps: MemoryFault(UnmappedAddress(4660))","message_truncated":false,"worker_code":125}}
"""


class ExecutionCompareTests(unittest.TestCase):
    def test_identical_traces_report_no_divergence(self) -> None:
        a = parse_execution_report(GOOD_TRACE, build_label="rev-a", commit="1111111")
        b = parse_execution_report(GOOD_TRACE, build_label="rev-b", commit="2222222")
        res = compare_executions(a, b)
        self.assertEqual(res.status, "identical")
        self.assertFalse(res.regression_detected)
        self.assertIsNone(res.earliest_divergence)
        self.assertEqual(res.summary["shared_service_call_prefix"], 3)
        self.assertEqual(res.summary["instruction_delta"], 0)

    def test_identifies_earliest_divergence_at_service_call_and_captures_rip_and_steps(self) -> None:
        a = parse_execution_report(GOOD_TRACE, build_label="good", commit="aaaa")
        b = parse_execution_report(SERVICE_DIVERGENCE_TRACE, build_label="bad", commit="bbbb")
        res = compare_executions(a, b)
        self.assertEqual(res.status, "diverged")
        self.assertTrue(res.regression_detected)
        self.assertIsNotNone(res.earliest_divergence)
        assert res.earliest_divergence is not None
        self.assertEqual(res.earliest_divergence.dimension, "service_calls")
        self.assertEqual(res.earliest_divergence.index, 1)
        self.assertEqual(res.summary["shared_service_call_prefix"], 1)
        self.assertEqual(res.summary["instruction_delta"], -39)
        self.assertEqual(res.candidate["terminal_rip"], "0x150001048")
        dims = [d.dimension for d in res.divergences]
        self.assertIn("faults", dims)
        self.assertIn("rip_trajectory", dims)
        self.assertIn("instruction_count", dims)
        self.assertIn("termination", dims)

        rendered_json = json.loads(format_comparison_json(res))
        self.assertEqual(rendered_json["earliest_divergence"]["dimension"], "service_calls")
        md = format_comparison_markdown(res)
        self.assertIn("Earliest Observable Divergence", md)
        self.assertIn("0x150001048", md)

    def test_startup_stage_regression_is_earliest_before_instructions(self) -> None:
        good = parse_execution_report(GOOD_TRACE, build_label="good")
        blocked = parse_execution_report(
            """\
trace program=app.exe policy=any entry_step_limit=none wall_limit_ms=15000
trace stage=parsed sections=2 entry_rva=0x1000
trace stage=mapped base=0x150000000 entry_va=0x0000000150001000
trace stage=relocated dir64_applied=0
run failed: unresolved import dependency: xgameruntime.dll!XGameRuntimeInitialize
xenora-startup {"schema_version":1,"events":[{"stage":"parsed","completed":true},{"stage":"mapped","completed":true},{"stage":"relocated","completed":true}],"last_completed_stage":"relocated","protocol":"complete","outcome":{"kind":"known_failure","phase":"startup","message":"unresolved import dependency: xgameruntime.dll!XGameRuntimeInitialize","message_truncated":false,"worker_code":125}}
""",
            build_label="blocked",
        )
        # Verify hex canonicalization worked on entry_va too
        self.assertEqual(blocked.entry_va, "0x150001000")
        res = compare_executions(good, blocked)
        self.assertTrue(res.regression_detected)
        assert res.earliest_divergence is not None
        self.assertEqual(res.earliest_divergence.dimension, "startup_stages")
        self.assertEqual(res.candidate["unresolved_imports"], ["xgameruntime.dll!XGameRuntimeInitialize"])

    def test_historical_snapshot_roundtrip_and_cli_compare(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            raw_log = root / "bad.log"
            raw_log.write_text(SERVICE_DIVERGENCE_TRACE, encoding="utf-8")
            good_log = root / "good.log"
            good_log.write_text(GOOD_TRACE, encoding="utf-8")
            snap = root / "good_snapshot.json"
            json_out = root / "cmp.json"
            md_out = root / "cmp.md"

            rc_snap = compare_cli.main(
                ["snapshot", str(good_log), "--out", str(snap), "--label", "v0.1", "--commit", "deadbeef"]
            )
            self.assertEqual(rc_snap, 0)
            loaded = load_execution_report(snap)
            self.assertEqual(loaded.commit, "deadbeef")
            self.assertEqual(loaded.guest_instructions, 61)

            rc_cmp = compare_cli.main(
                [
                    "compare",
                    str(snap),
                    str(raw_log),
                    "--json-out",
                    str(json_out),
                    "--md-out",
                    str(md_out),
                    "--fail-on-regression",
                ]
            )
            self.assertEqual(rc_cmp, 1)
            payload = json.loads(json_out.read_text(encoding="utf-8"))
            self.assertTrue(payload["regression_detected"])
            self.assertIn("`service_calls`", md_out.read_text(encoding="utf-8"))

    def test_handles_missing_empty_malformed_and_incomplete_reports_safely(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            missing = load_execution_report(root / "does_not_exist.log", build_label="missing")
            empty_p = root / "empty.log"
            empty_p.write_text("", encoding="utf-8")
            empty = load_execution_report(empty_p, build_label="empty")

            malformed_p = root / "bad.json"
            malformed_p.write_text("{not valid json", encoding="utf-8")
            malformed = load_execution_report(malformed_p, build_label="bad")

            truncated_trace = parse_execution_report(
                """\
trace program=app.exe policy=any entry_step_limit=none wall_limit_ms=15000
[service-enter] module=kernel32.dll symbol="Sleep" status=Stub
xenora-startup {"schema_version":1,"broken":
""",
                build_label="truncated",
            )

            self.assertEqual(missing.source_kind, "missing_file")
            self.assertEqual(empty.source_kind, "empty")
            self.assertEqual(malformed.source_kind, "malformed_json")
            self.assertEqual(len(truncated_trace.service_calls), 1)
            self.assertEqual(truncated_trace.service_calls[0].result, "<incomplete-no-leave>")
            self.assertTrue(truncated_trace.parse_warnings)

            cmp_res = compare_executions(parse_execution_report(GOOD_TRACE), malformed)
            self.assertEqual(cmp_res.status, "incomplete")
            assert cmp_res.earliest_divergence is not None
            self.assertEqual(cmp_res.earliest_divergence.dimension, "parse_validity")


if __name__ == "__main__":
    unittest.main()
