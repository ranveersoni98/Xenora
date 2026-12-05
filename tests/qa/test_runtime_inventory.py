# SPDX-License-Identifier: GPL-3.0-or-later
import json
import unittest
from pathlib import Path

from qa.runtime_inventory import (
    build_runtime_inventory,
    compact_runtime,
    dumps_runtime,
    parse_services_text,
)

ROOT = Path(__file__).resolve().parents[2]

SAMPLE = """
# comment
service kernel32.dll GetCurrentProcess() -> handle
    handler get_current_process
    status implemented
    alias api-ms-win-core-processthreads-l1-1-0.dll
    fails never
    ref processthreadsapi.h GetCurrentProcess
    test identity_services_return_documented_pseudo_handles_and_ids

service ucrtbase.dll sqrt(x: f64) -> f64
    handler crt_sqrt
    status partial
    fails NaN for a negative argument
    ref math.h sqrt
    test crt_math_guest_dispatch

service ucrtbase.dll _read(fd: i32, buffer: ptr, count: u32) -> i32
    handler crt_read
    before run_pending_writer_for_fd(fd)
    status implemented
    test read_reports_bad_descriptors
"""

NO_BEFORE_SAMPLE = SAMPLE.replace("    before run_pending_writer_for_fd(fd)\n", "")

CALLBACK_SAMPLE = """
callback kernel32.dll FlsFree(index: u32) -> u32
    handler fls_free
    status partial
    alias api-ms-win-core-fibers-l1-1-0.dll
    fails invalid index
    ref fibersapi.h FlsFree
    test fls_frees_slots
"""


class RuntimeInventory(unittest.TestCase):
    def test_parse_separates_aliases(self):
        services = parse_services_text(SAMPLE)
        self.assertEqual(len(services), 3)
        self.assertEqual(services[0].status, "implemented")
        self.assertEqual(services[0].aliases, ["api-ms-win-core-processthreads-l1-1-0.dll"])
        self.assertEqual(services[1].library, "ucrtbase.dll")
        self.assertEqual(services[2].before, "run_pending_writer_for_fd(fd)")

    def test_parse_module_service_record(self):
        services = parse_services_text(
            SAMPLE.replace("service kernel32.dll", "module_service kernel32.dll")
            + CALLBACK_SAMPLE
        )
        self.assertEqual(len(services), 4)
        self.assertTrue(services[0].module_service)
        self.assertFalse(services[0].callback)
        self.assertEqual(services[0].key, "kernel32.dll!GetCurrentProcess")
        self.assertEqual(services[0].aliases, ["api-ms-win-core-processthreads-l1-1-0.dll"])
        self.assertTrue(services[-1].callback)
        self.assertTrue(all(not service.module_service for service in services[1:]))

    def test_parse_callback_task_with_module_service(self):
        services = parse_services_text(
            CALLBACK_SAMPLE.replace(
                "callback kernel32.dll", "callback module_service kernel32.dll"
            )
        )
        self.assertEqual(len(services), 1)
        task = services[0]
        self.assertTrue(task.callback)
        self.assertTrue(task.module_service)
        self.assertEqual(task.key, "kernel32.dll!FlsFree")
        self.assertEqual(task.signature, "(index: u32) -> u32")
        self.assertEqual(task.handler, "fls_free")
        with self.assertRaisesRegex(ValueError, "bad service header"):
            parse_services_text(
                CALLBACK_SAMPLE.replace(
                    "callback kernel32.dll", "service module_service kernel32.dll"
                )
            )

    def test_parse_callback_task_record(self):
        services = parse_services_text(SAMPLE + CALLBACK_SAMPLE)
        self.assertEqual(len(services), 4)
        self.assertTrue(all(not s.callback for s in services[:-1]))
        task = services[-1]
        self.assertTrue(task.callback)
        self.assertEqual(task.key, "kernel32.dll!FlsFree")
        self.assertEqual(task.signature, "(index: u32) -> u32")
        self.assertEqual(task.handler, "fls_free")
        self.assertEqual(task.status, "partial")
        self.assertEqual(task.aliases, ["api-ms-win-core-fibers-l1-1-0.dll"])

    def test_callback_task_dispatch_shape_is_enforced(self):
        for kind in ("f32", "f64", "out<8>"):
            with self.subTest(kind=kind):
                with self.assertRaisesRegex(ValueError, "callback task does not carry"):
                    parse_services_text(CALLBACK_SAMPLE.replace("index: u32", f"index: {kind}"))
        with self.assertRaisesRegex(ValueError, "callback task has no before hook"):
            parse_services_text(
                CALLBACK_SAMPLE.replace("index: u32", "index: i32")
                + "    before run_pending_writer_for_fd(index)\n"
            )
        with self.assertRaisesRegex(ValueError, "bad service header"):
            parse_services_text(CALLBACK_SAMPLE.replace("(index: u32)", ""))
        with self.assertRaisesRegex(ValueError, "invalid callback task parameter"):
            parse_services_text(CALLBACK_SAMPLE.replace("index: u32", "index"))
        with self.assertRaisesRegex(ValueError, "duplicate callback task parameter"):
            parse_services_text(CALLBACK_SAMPLE.replace("index: u32", "index: u32, index: ptr"))

    def test_parse_data_export_record(self):
        services = parse_services_text(
            """
data msvcrt.dll __argc
    provider argc_data
    status partial
    ref stdlib.h __argc
    test legacy_data_imports_bind_the_crt_variable_cells
"""
        )
        self.assertEqual(len(services), 1)
        self.assertEqual(services[0].signature, "variable")
        self.assertFalse(services[0].callback)
        self.assertEqual(services[0].handler, "")
        self.assertEqual(services[0].provider, "argc_data")
        self.assertEqual(services[0].status, "partial")

    def test_data_export_shape_is_enforced(self):
        data = """
data msvcrt.dll __argc
    provider argc_data
    status partial
    ref stdlib.h __argc
    test legacy_data_imports_bind_the_crt_variable_cells
"""
        with self.assertRaisesRegex(ValueError, "no handler"):
            parse_services_text(data + "    handler argc_handler\n")
        with self.assertRaisesRegex(ValueError, "only a data export"):
            parse_services_text(SAMPLE + "    provider argc_data\n")
        with self.assertRaisesRegex(ValueError, "incomplete service"):
            parse_services_text(data.replace("    provider argc_data\n", ""))

    def test_parse_still_rejects_unknown_fields(self):
        with self.assertRaisesRegex(ValueError, "unknown field 'after'"):
            parse_services_text(SAMPLE + "    after unknown_hook(fd)\n")

    def test_malformed_and_unsupported_before_hooks_are_rejected(self):
        for field, expected in (
            ("before run_pending_writer_for_fd\n", "invalid before hook"),
            ("before run_pending_writer_for_fd(fd\n", "invalid before hook"),
            ("before unknown_hook(fd)\n", "unknown before hook"),
            ("before run_pending_writer_for_fd(buffer)\n", "unknown before hook"),
        ):
            with self.subTest(field=field.strip()):
                with self.assertRaisesRegex(ValueError, expected):
                    parse_services_text(NO_BEFORE_SAMPLE + "    " + field)

    def test_duplicate_before_hook_is_rejected(self):
        with self.assertRaisesRegex(ValueError, "duplicate field 'before'"):
            parse_services_text(SAMPLE + "    before run_pending_writer_for_fd(fd)\n")

    def test_json_keeps_additive_before_metadata(self):
        inv = build_runtime_inventory(ROOT)
        data = json.loads(dumps_runtime(inv))
        self.assertEqual(data["service_count"], inv.service_count)
        self.assertEqual(len(data["services"]), inv.service_count)
        self.assertTrue(all("before" in service for service in data["services"]))
        self.assertTrue(all(isinstance(service["callback"], bool) for service in data["services"]))
        self.assertIn("FlsFree", [s["symbol"] for s in data["services"] if s["callback"]])
        self.assertEqual(
            [s["before"] for s in data["services"] if s["before"]],
            ["run_pending_writer_for_stream(stream)", "run_pending_writer_for_fd(fd)"],
        )

    def test_live_registry(self):
        inv = build_runtime_inventory(ROOT)
        self.assertGreaterEqual(inv.service_count, 20)
        self.assertEqual(
            inv.service_count,
            inv.by_status.get("implemented", 0)
            + inv.by_status.get("partial", 0)
            + inv.by_status.get("stub", 0),
        )
        self.assertEqual(inv.independently_verified, [])
        self.assertGreater(inv.alias_count, 0)
        # Aliases are separate records pointing at canonical services.
        self.assertTrue(all("canonical" in a and "alias" in a for a in inv.aliases))
        self.assertTrue(all("!" in a["canonical"] for a in inv.aliases))
        hooks = [s["before"] for s in inv.services if s["before"]]
        self.assertEqual(
            hooks, ["run_pending_writer_for_stream(stream)", "run_pending_writer_for_fd(fd)"]
        )
        text = compact_runtime(inv)
        self.assertIn(f"services={inv.service_count}", text)
        self.assertIn("verified=0", text)


if __name__ == "__main__":
    unittest.main()
