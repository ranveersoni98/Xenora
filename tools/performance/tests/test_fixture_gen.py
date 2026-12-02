# SPDX-License-Identifier: GPL-3.0-or-later
"""Unit tests for the clean-room PE32+ and trace fixture generator."""

from __future__ import annotations

from pathlib import Path
import sys
import tempfile
import unittest

TOOLS_PERF = Path(__file__).resolve().parents[1]
if str(TOOLS_PERF) not in sys.path:
    sys.path.insert(0, str(TOOLS_PERF))

from fixture_gen import (
    _naive_build_pe_concat,
    build_pe32plus,
    run_generator_benchmark,
    stream_coverage_fixture,
)
from trace_stream import stream_cpu_coverage_csv


class FixtureGenTests(unittest.TestCase):
    def test_pe_kernels_match_naive_and_have_exact_headers(self) -> None:
        for kind in ("alu-loop", "mem-stride", "branch-loop", "large-text"):
            data, spec = build_pe32plus(kind, 128)
            self.assertEqual(data, _naive_build_pe_concat(kind, 128))
            self.assertEqual(data[:2], b"MZ")
            self.assertEqual(data[0x80:0x84], b"PE\0\0")
            self.assertEqual(spec.file_bytes, len(data))
            self.assertEqual(len(spec.sha256), 64)

    def test_streamed_coverage_fixture_validates_through_stream_parser(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "cov.csv"
            meta = stream_coverage_fixture(path, 2500)
            parsed = stream_cpu_coverage_csv(path)
            self.assertEqual(parsed["rows"], 2500)
            self.assertEqual(parsed["sha256"], meta["sha256"])

    def test_generator_benchmark_runs_cleanly(self) -> None:
        bench = run_generator_benchmark(pe_reps=50, trace_rows=5000)
        self.assertEqual(bench["pe_generation"]["iterations"], 50)
        self.assertEqual(bench["trace_corpus_generation"]["rows"], 5000)


if __name__ == "__main__":
    unittest.main()
