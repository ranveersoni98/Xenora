# SPDX-License-Identifier: GPL-3.0-or-later
"""SKYFALL V74 Sentinel tool tests with authored fixture logs."""
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "scripts" / "sentinel"))
import bench  # noqa: E402
import crash_report  # noqa: E402
import log_analyzer  # noqa: E402
import regression_bisector  # noqa: E402

SAMPLE_LOG = """\
[startup] beginning
[service-enter] x
[PHOENIX-V44-PSO] pipeline created
thread 'main' panicked at /Users/alice/private/secret.rs:10:5:
index out of bounds
MemoryFault(UnmappedAddress(0x1234abcd)) at 0xdeadbeef
MemoryFault(UnmappedAddress(0x2222)) at 0x3333
IllegalInstruction(0xFE) unsupported host service
trace stage=exit entry_steps=424242 exit=ProcessExit(3)
"""


class LogAnalyzerTest(unittest.TestCase):
    def test_classifies_dedupes_and_redacts(self):
        summary = log_analyzer.analyze(iter(SAMPLE_LOG.splitlines(True)))
        self.assertEqual(summary["schema_version"], 1)
        self.assertEqual(summary["lines"], 9)
        self.assertEqual(summary["exit_reason"], "ProcessExit(3)")
        self.assertEqual(summary["categories"]["memory_fault"]["count"], 2)
        self.assertEqual(summary["categories"]["panic"]["count"], 1)
        rendered = log_analyzer.render_markdown(summary)
        self.assertIn("memory_fault", rendered)
        self.assertNotIn("alice", rendered)
        self.assertNotIn("0x1234abcd", rendered)

    def test_pipeline_creation_alone_is_not_gpu_success(self):
        summary = log_analyzer.analyze(
            iter(["[PHOENIX-V44-PSO] pipeline created frames=0\n"]))
        self.assertIsNone(summary["exit_reason"])
        self.assertEqual(summary["categories"], {})

    def test_trace_buffering_is_bounded_on_marker_heavy_logs(self):
        def lines():
            for _ in range(log_analyzer.MAX_TRACE_LINES + 5_000):
                yield "trace stage=exit entry_steps=1 exit=ProcessExit(0)\n"

        summary = log_analyzer.analyze(lines())
        self.assertEqual(summary["lines"], log_analyzer.MAX_TRACE_LINES + 5_000)
        self.assertTrue(summary["trace_truncated"])

    def test_signature_storage_is_bounded(self):
        def lines():
            for i in range(log_analyzer.MAX_SIGNATURES + 10):
                yield f"thread 'm' panicked at module{i}.rs:1:1\n"

        summary = log_analyzer.analyze(lines())
        self.assertTrue(summary["signatures_truncated"])
        self.assertEqual(
            summary["categories"]["panic"]["unique_signatures"],
            log_analyzer.MAX_SIGNATURES,
        )

    def test_compare_reports_introduced_and_resolved(self):
        base = log_analyzer.analyze(iter(["MemoryFault(UnmappedAddress(0x1))\n"]))
        current = log_analyzer.analyze(iter(["thread 'm' panicked at x.rs:1:1\n"]))
        diff = log_analyzer.compare_summaries(base, current)
        self.assertIn("panic", diff["introduced_or_increased"])
        self.assertIn("memory_fault", diff["resolved_or_decreased"])
        # Signature level: the panic signature is introduced and the
        # memory-fault signature is resolved, even though only the top
        # repeated failures are retained in a summary.
        self.assertTrue(
            any(k.startswith("panic:") for k in diff["introduced_signatures"]),
            diff["introduced_signatures"],
        )
        self.assertTrue(
            any(k.startswith("memory_fault:") for k in diff["resolved_signatures"]),
            diff["resolved_signatures"],
        )
        # Identical summaries introduce and resolve nothing at either level.
        same = log_analyzer.compare_summaries(base, base)
        self.assertEqual(same["introduced_signatures"], {})
        self.assertEqual(same["resolved_signatures"], {})


class CrashReportTest(unittest.TestCase):
    def test_allowlist_and_redaction(self):
        doctor = {"facts": {
            "xenora_version": "0.1.0",
            "metal_default_device": "Apple M5",
            "home_directory": "/Users/alice",
            "save_dir": "/Users/alice/saves",
        }}
        report = crash_report.build_report(iter(SAMPLE_LOG.splitlines(True)), doctor)
        self.assertEqual(report["kind"], "xenora-crash-report")
        self.assertEqual(report["exit_reason"], "ProcessExit(3)")
        self.assertEqual(set(report["doctor_facts"]), {"xenora_version", "metal_default_device"})
        self.assertNotIn("alice", str(report))


class BisectorTest(unittest.TestCase):
    def test_binary_search_with_skips(self):
        revisions = [f"r{i}" for i in range(8)]

        def runner(rev):
            index = int(rev[1:])
            if index == 3:
                return "skip", "explicit"
            return ("bad", "exit 1") if index >= 5 else ("good", "exit 0")

        report = regression_bisector.bisect(revisions, runner, 0, 7)
        self.assertEqual(report["first_bad_revision"], "r5")
        self.assertEqual(report["results"]["r3"]["classification"], "skip")

    def test_classify(self):
        self.assertEqual(regression_bisector.classify(0), "good")
        self.assertEqual(regression_bisector.classify(1), "bad")
        self.assertEqual(regression_bisector.classify(2), "skip")


class IronheartDiagnosticsTest(unittest.TestCase):
    """IRONHEART V1 (§18): expanded categories and secret redaction."""

    def test_new_categories_classify_specific_failures(self):
        lines = [
            "InvalidConfig: queue capacity must be 1..=32\n",
            "PeError::InvalidHeaderSize for image\n",
            "initialization failed: device unavailable\n",
            "CoreAudio output could not be opened\n",
            "save commit failed: No space left on device\n",
            "deadlock detected in scheduler\n",
            "operation cancelled by caller E_ABORT\n",
            "shutdown incomplete: output still closing\n",
            "stale resource handle rejected\n",
            "DBT translation error at block\n",
        ]
        summary = log_analyzer.analyze(iter(lines))
        for category in (
            "configuration", "image_admission", "initialization", "audio",
            "io_error", "synchronization", "cancellation", "shutdown",
            "resource_lifetime", "cpu_execution",
        ):
            self.assertEqual(summary["categories"][category]["count"], 1, category)

    def test_secret_values_never_reach_examples_or_markdown(self):
        lines = [
            "thread 'main' panicked at mod.rs:1:1 token=supersecretvalue123\n",
            "Authorization: Bearer abcdefghij0123456789 failed downstream\n",
            "password=hunter2hunter2 in config dump MemoryFault(UnmappedAddress(0))\n",
        ]
        summary = log_analyzer.analyze(iter(lines))
        rendered = log_analyzer.render_markdown(summary)
        blob = rendered + str(summary["top_repeated_failures"])
        for secret in ("supersecretvalue123", "abcdefghij0123456789", "hunter2hunter2"):
            self.assertNotIn(secret, blob)
        self.assertIn("[REDACTED]", blob)
        self.assertNotIn("supersecretvalue123", log_analyzer.redact(lines[0]))

    def test_categorized_secret_lines_never_leak_the_secret(self):
        # Each line carries a failure-category marker so it is promoted to
        # a signature example — the path that previously leaked Bearer
        # tokens (key=value consumed only "Bearer"), quoted JSON-style
        # passwords, and URL userinfo passwords.
        lines = [
            "thread 'main' panicked at mod.rs:1:1 Authorization: Bearer abcdefghij0123456789\n",
            'thread \'main\' panicked at mod.rs:1:1 {"password": "hunter2hunter2"}\n',
            "thread 'main' panicked at mod.rs:1:1 https://user:hunter2hunter2@example.com/x\n",
            "MemoryFault(UnmappedAddress(0)) api_key='singlequotedsecret99'\n",
        ]
        summary = log_analyzer.analyze(iter(lines))
        blob = log_analyzer.render_markdown(summary) + str(summary["top_repeated_failures"])
        for secret in ("abcdefghij0123456789", "hunter2hunter2", "singlequotedsecret99"):
            self.assertNotIn(secret, blob)
        self.assertIn("[REDACTED]", blob)


class BenchTest(unittest.TestCase):
    def test_measure_records_samples_and_failures(self):
        result = bench.measure(f"{sys.executable} -c \"pass\"", repeats=2, timeout=30)
        self.assertEqual(len(result["samples_seconds"]), 2)
        self.assertEqual(result["failures"], 0)
        self.assertGreaterEqual(result["median_seconds"], 0.0)
        bad = bench.measure("exit 3", repeats=1, timeout=30)
        self.assertEqual(bad["failures"], 1)


if __name__ == "__main__":
    unittest.main()
