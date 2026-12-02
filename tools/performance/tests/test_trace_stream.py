# SPDX-License-Identifier: GPL-3.0-or-later
"""Unit and equivalence tests for streaming trace & diagnostic analysis."""

from __future__ import annotations

import json
from pathlib import Path
import sys
import tempfile
import unittest

TOOLS_PERF = Path(__file__).resolve().parents[1]
if str(TOOLS_PERF) not in sys.path:
    sys.path.insert(0, str(TOOLS_PERF))

from trace_stream import (
    _naive_cpu_coverage_baseline,
    _naive_trace_baseline,
    run_streaming_benchmark,
    stream_cpu_coverage_csv,
    stream_execution_trace,
    stream_jsonl_acceptance,
)


class StreamingTraceTests(unittest.TestCase):
    def test_streaming_trace_matches_naive_baseline(self) -> None:
        log = "\n".join(
            [
                "trace program=app.exe policy=any entry_step_limit=none wall_limit_ms=15000",
                "trace stage=parsed sections=2 entry_rva=0x1000",
                "trace stage=mapped base=0x150000000 entry_va=0x150001000",
                "[jit-cache] capacity_bytes=4194304 recycling=enabled",
                "[jit-cache] recycled=2 previous_used_bytes=2000000 capacity_bytes=4194304",
                "trace stage=exit entry_steps=12345 exit=ProcessExit(0)",
            ]
        ) + "\n"
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "trace.log"
            p.write_text(log, encoding="utf-8")
            self.assertEqual(stream_execution_trace(p), _naive_trace_baseline(p))

    def test_streaming_cpu_coverage_matches_naive_and_rejects_malformed(self) -> None:
        csv_text = (
            "rva,va,bytes,mnemonic,dbt_supported,interp_supported,notes\n"
            "0x00001000,0x0000000140001000,48 89 c8,mov,true,true,ok\n"
            "0x00001004,0x0000000140001004,0f 05,syscall,false,false,unsupported\n"
            "0x00001008,0x0000000140001008,0f 05,syscall,false,true,partial\n"
        )
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "cpu_coverage.csv"
            p.write_text(csv_text, encoding="utf-8")
            self.assertEqual(stream_cpu_coverage_csv(p), _naive_cpu_coverage_baseline(p))

            bad = Path(tmp) / "bad.csv"
            bad.write_text("rva,va\n0x1,0x2\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                stream_cpu_coverage_csv(bad)

    def test_streaming_jsonl_acceptance_counts(self) -> None:
        rows = [
            {"metric": "cpu/integer/dbt-warm", "status": "measured", "median": 3.0},
            {"metric": "metal/compute", "status": "failed", "error": "boom"},
            {"metric": "startup/single", "status": "measured", "median": 1500.0},
        ]
        with tempfile.TemporaryDirectory() as tmp:
            p = Path(tmp) / "v8.jsonl"
            p.write_text("\n".join(json.dumps(r) for r in rows) + "\n", encoding="utf-8")
            out = stream_jsonl_acceptance(p)
            self.assertEqual(out["records"], 3)
            self.assertEqual(out["status_counts"], {"failed": 1, "measured": 2})
            self.assertEqual(out["failed_sample"], ["metal/compute"])

    def test_streaming_benchmark_reduces_peak_heap(self) -> None:
        res = run_streaming_benchmark(rows=10_000)
        self.assertGreater(res["csv_coverage"]["memory_reduction_ratio"], 5.0)
        self.assertGreater(res["execution_trace"]["memory_reduction_ratio"], 5.0)


if __name__ == "__main__":
    unittest.main()
