# SPDX-License-Identifier: GPL-3.0-or-later
#
# Tests for scripts/generate-flags-manifest.py: the curated manifest must stay
# in sync with the Rust CLI sources, and --check must detect a stale file.

import importlib.util
import json
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location(
    "generate_flags_manifest", ROOT / "scripts" / "generate-flags-manifest.py"
)
MODULE = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(MODULE)


class ManifestTests(unittest.TestCase):
    def test_curated_table_matches_the_sources(self):
        self.assertEqual(MODULE.verify(ROOT), [])

    def test_rendering_is_deterministic(self):
        first = MODULE.render(MODULE.build_manifest())
        second = MODULE.render(MODULE.build_manifest())
        self.assertEqual(first, second)

    def test_check_accepts_the_committed_manifest(self):
        self.assertEqual(MODULE.main(["--check"], root=ROOT), 0)

    def test_flag_scan_covers_the_run_parser(self):
        flags = MODULE.scanned_run_flags(ROOT)
        for expected in ("--pe", "--present-window", "--metalfx", "--no-wall-limit"):
            self.assertIn(expected, flags)
        self.assertNotIn("--", flags)

    def test_declared_options_have_renderable_metadata(self):
        document = MODULE.build_manifest()
        options = {option["id"]: option for option in document["options"]}
        self.assertEqual(options["run.present-window"]["value"]["kind"], "switch")
        self.assertEqual(
            [choice["value"] for choice in options["run.graphics-backend"]["value"]["choices"]],
            ["reference", "metal"],
        )
        self.assertEqual(options["env.XENORA_THREADS"]["value"]["kind"], "enum")
        self.assertIn("env.XENORA_PRESENT_SHA256", options)
        surfaces = {"dedicated", "advanced", "settings", "hidden"}
        self.assertTrue(all(option["surface"] in surfaces for option in document["options"]))

    def test_check_rejects_a_stale_manifest(self):
        with tempfile.TemporaryDirectory() as directory:
            manifest = Path(directory) / "cli-flags.json"
            manifest.write_text(MODULE.render(MODULE.build_manifest()), encoding="utf-8")
            self.assertEqual(MODULE.main(["--check", "--manifest", str(manifest)], root=ROOT), 0)
            document = json.loads(manifest.read_text(encoding="utf-8"))
            document["options"].pop()
            manifest.write_text(json.dumps(document), encoding="utf-8")
            self.assertEqual(MODULE.main(["--check", "--manifest", str(manifest)], root=ROOT), 1)

    def test_check_rejects_a_missing_manifest(self):
        with tempfile.TemporaryDirectory() as directory:
            manifest = Path(directory) / "cli-flags.json"
            self.assertEqual(MODULE.main(["--check", "--manifest", str(manifest)], root=ROOT), 1)


if __name__ == "__main__":
    unittest.main()
